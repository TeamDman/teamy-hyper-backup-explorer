use crate::annicuration::AnnicurationProject;
use crate::annicuration::BACKUP_TREE_VIEW_ID;
use crate::annicuration::DecompressionQueueProjection;
use crate::annicuration::EnsureDecompressedOutcome;
use crate::annicuration::EnsureDecompressedRequest;
use crate::annicuration::INDICATED_ITEMS_VIEW_ID;
use crate::annicuration::ProjectEvent;
use crate::annicuration::RecentProjectsFile;
use crate::annicuration::ensure_decompressed_output_cancellable;
use crate::annicuration::read_recent_projects;
use crate::annicuration::record_recent_project;
use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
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
use crate::ui::behavior::PreviewWorkPriority;
use crate::ui::behavior::PreviewWorkQueueRow;
use crate::ui::behavior::PreviewWorkQueueSnapshot;
use crate::ui::behavior::PreviewWorkState;
use crate::ui::behavior::TreeViewId;
use crate::ui::behavior::capture_tree_layout;
use crate::ui::behavior::create_default_tree;
use crate::ui::behavior::restore_tree_from_layout;
use crate::ui::detached_worker_pool::DetachedWorkerPool;
use crate::ui::preview::LoadedPreviewResult;
use crate::ui::preview::PreviewCancellationToken;
use crate::ui::preview::is_previewable_image_name;
use crate::ui::preview::load_preview_result_cancellable;
use crate::ui::state::HyperBackupUiState;
use crate::ui::state::SelectedEntry;
use crate::ui::state::SelectionRequest;
use crate::ui::state::VisibleTreeEntry;
use eframe::egui;
use eyre::eyre;
use rfd::FileDialog;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::thread::available_parallelism;
use std::time::Duration;
#[cfg(feature = "tracy")]
use tracing::debug_span;
use tracing::info_span;
#[cfg(feature = "tracy")]
use tracing::span::EnteredSpan;
use winit::application::ApplicationHandler;
use winit::event::DeviceEvent;
use winit::event::DeviceId;
use winit::event::StartCause;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoop;
use winit::window::WindowId;

const HOVER_PREFETCH_DELAY_SECONDS: f64 = 0.2;

fn max_running_preview_jobs() -> usize {
    available_parallelism().map_or(4, std::num::NonZeroUsize::get)
}

fn effective_preview_concurrent_loading_limit(configured_limit: usize) -> usize {
    if configured_limit == 0 {
        return max_running_preview_jobs();
    }

    configured_limit.clamp(1, 64)
}

/// # Errors
///
/// This function will return an error if the native eframe UI fails to start.
pub fn run_ui(initial_archive: Option<BackupArchive>) -> eyre::Result<()> {
    let title = "Teamy Hyper Backup Explorer".to_string();
    let mut background_runtime = Some(UiBackgroundRuntime::new()?);
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]),
        ..Default::default()
    };

    let event_loop = EventLoop::<eframe::UserEvent>::with_user_event()
        .build()
        .map_err(|error| eyre!("Failed to build UI event loop: {error}"))?;

    let app = eframe::create_native(
        &title,
        native_options,
        Box::new(move |_cc| {
            let background_runtime = background_runtime
                .take()
                .ok_or_else(|| eyre!("UI background runtime should initialize once"))?;
            Ok(Box::new(HyperBackupUiApp::new(
                initial_archive.clone(),
                background_runtime,
            )))
        }),
        &event_loop,
    );

    event_loop
        .run_app(&mut TracedUiEventLoop::new(app))
        .map_err(|error| eyre!("Failed to run UI event loop: {error}"))
}

struct TracedUiEventLoop<'a> {
    inner: eframe::EframeWinitApplication<'a>,
    #[cfg(feature = "tracy")]
    waiting_span: Option<EnteredSpan>,
}

impl<'a> TracedUiEventLoop<'a> {
    fn new(inner: eframe::EframeWinitApplication<'a>) -> Self {
        Self {
            inner,
            #[cfg(feature = "tracy")]
            waiting_span: None,
        }
    }

    #[cfg(feature = "tracy")]
    fn leave_wait(&mut self) {
        self.waiting_span.take();
    }

    #[cfg(feature = "tracy")]
    fn enter_wait(&mut self) {
        if self.waiting_span.is_none() {
            self.waiting_span = Some(info_span!("ui_event_loop_wait").entered());
        }
    }

    #[cfg(not(feature = "tracy"))]
    fn leave_wait(&mut self) {}

    #[cfg(not(feature = "tracy"))]
    fn enter_wait(&mut self) {}
}

impl ApplicationHandler<eframe::UserEvent> for TracedUiEventLoop<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_wait();
        info_span!("ui_event_loop_resumed").in_scope(|| {
            self.inner.resumed(event_loop);
        });
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.leave_wait();
        info_span!("ui_event_loop_window_event").in_scope(|| {
            self.inner.window_event(event_loop, window_id, event);
        });
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.leave_wait();
        info_span!("ui_event_loop_new_events").in_scope(|| {
            self.inner.new_events(event_loop, cause);
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: eframe::UserEvent) {
        self.leave_wait();
        info_span!("ui_event_loop_user_event").in_scope(|| {
            self.inner.user_event(event_loop, event);
        });
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: DeviceId,
        event: DeviceEvent,
    ) {
        self.leave_wait();
        info_span!("ui_event_loop_device_event").in_scope(|| {
            self.inner.device_event(event_loop, device_id, event);
        });
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        info_span!("ui_event_loop_about_to_wait").in_scope(|| {
            self.inner.about_to_wait(event_loop);
        });
        self.enter_wait();
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_wait();
        info_span!("ui_event_loop_suspended").in_scope(|| {
            self.inner.suspended(event_loop);
        });
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_wait();
        info_span!("ui_event_loop_exiting").in_scope(|| {
            self.inner.exiting(event_loop);
        });
        #[cfg(feature = "tracy")]
        {
            self.waiting_span.take();
        }
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_wait();
        info_span!("ui_event_loop_memory_warning").in_scope(|| {
            self.inner.memory_warning(event_loop);
        });
    }
}

#[derive(Debug)]
struct UiBackgroundRuntime {
    workers: DetachedWorkerPool,
}

impl UiBackgroundRuntime {
    fn new() -> eyre::Result<Self> {
        Ok(Self {
            workers: DetachedWorkerPool::new(max_running_preview_jobs(), "teamy-ui-bg")?,
        })
    }

    fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        self.workers.spawn(job);
    }
}

#[derive(Debug)]
struct HyperBackupUiApp {
    background_runtime: UiBackgroundRuntime,
    shutting_down: bool,
    archive: Option<BackupArchive>,
    active_backup_path: Option<PathBuf>,
    project: Option<AnnicurationProject>,
    recent_projects: RecentProjectsFile,
    project_open: ProjectOpenState,
    status_message: Option<String>,
    queue: DecompressionQueueState,
    preview_load: PreviewLoadState,
    file_types: FileTypeState,
    backup_tree_discovery: BackupTreeDiscoveryState,
    persisted_tree_restore: PersistedTreeRestoreState,
    selection_history: SelectionHistoryState,
    last_selection_view: TreeViewId,
    state: HyperBackupUiState,
    tree: egui_tiles::Tree<HyperBackupUiPane>,
}

impl HyperBackupUiApp {
    fn new(
        initial_archive: Option<BackupArchive>,
        background_runtime: UiBackgroundRuntime,
    ) -> Self {
        let active_backup_path = initial_archive
            .as_ref()
            .map(|archive| archive.bkpi_path().to_path_buf());
        Self {
            background_runtime,
            shutting_down: false,
            archive: initial_archive,
            active_backup_path,
            project: None,
            recent_projects: read_recent_projects(&APP_HOME).unwrap_or_default(),
            project_open: ProjectOpenState::default(),
            status_message: None,
            queue: DecompressionQueueState::default(),
            preview_load: PreviewLoadState::default(),
            file_types: FileTypeState::default(),
            backup_tree_discovery: BackupTreeDiscoveryState::default(),
            persisted_tree_restore: PersistedTreeRestoreState::default(),
            selection_history: SelectionHistoryState::default(),
            last_selection_view: TreeViewId::BackupTree,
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
        self.cancel_persisted_tree_restore();
        self.cancel_decompression_jobs();
    }

    fn reset_loaded_project_state(&mut self) {
        self.archive = None;
        self.active_backup_path = None;
        self.project = None;
        self.reset_preview_load_state();
        self.file_types = FileTypeState::default();
        self.backup_tree_discovery = BackupTreeDiscoveryState::default();
        self.persisted_tree_restore = PersistedTreeRestoreState::default();
        self.selection_history = SelectionHistoryState::default();
        self.last_selection_view = TreeViewId::BackupTree;
        self.state = HyperBackupUiState::default();
        self.queue = DecompressionQueueState::default();
        self.tree = create_default_tree();
    }

    fn open_project(&mut self, path: &Path) {
        if self.project_open.is_loading() {
            self.status_message = Some("A project is already loading".to_string());
            return;
        }

        self.cancel_background_workers();
        self.reset_loaded_project_state();

        let requested_path = path.to_path_buf();
        let (sender, receiver) = mpsc::channel();
        self.project_open = ProjectOpenState {
            requested_path: Some(requested_path.clone()),
            progress: Some(ProjectOpenProgress::OPENING_PROJECT),
            receiver: Some(receiver),
        };
        self.status_message = Some(format!("Opening project {}", requested_path.display()));

        thread::spawn(move || open_project_in_background(requested_path, sender));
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
                self.reset_loaded_project_state();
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
                self.reset_loaded_project_state();
                self.active_backup_path = Some(canonical.clone());
                self.archive = Some(archive);
                self.status_message = Some(format!("Opened backup {}", canonical.display()));
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to open backup: {error}"));
            }
        }
    }

    fn poll_project_open(&mut self) {
        let mut updates = Vec::new();
        let mut disconnected = false;
        if let Some(receiver) = self.project_open.receiver.as_ref() {
            loop {
                match receiver.try_recv() {
                    Ok(update) => updates.push(update),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        for update in updates {
            match update {
                ProjectOpenUpdate::Progress(progress) => {
                    self.project_open.progress = Some(progress);
                    self.status_message = Some(format!("Opening project: {}", progress.label));
                }
                ProjectOpenUpdate::Completed(result) => {
                    self.project_open.receiver = None;
                    self.project_open.progress = None;
                    self.project_open.requested_path = None;
                    match *result {
                        Ok(opened) => self.apply_opened_project(opened),
                        Err(error) => {
                            self.status_message = Some(error);
                        }
                    }
                }
            }
        }

        if disconnected && self.project_open.is_loading() {
            self.project_open.receiver = None;
            self.project_open.progress = None;
            self.project_open.requested_path = None;
            self.status_message =
                Some("Project open worker stopped before reporting a result".to_string());
        }
    }

    fn apply_opened_project(&mut self, opened: OpenedProjectState) {
        let has_archive = opened.archive.is_some();
        let expanded_path_count = opened
            .project
            .projection()
            .tree_view_state(BACKUP_TREE_VIEW_ID)
            .map_or(0, |state| state.expanded_paths().len());
        let has_panel_layout = opened.project.config().ui_state.panel_layout.is_some();
        let _span = info_span!(
            "apply_opened_project_state",
            has_archive,
            expanded_path_count,
            has_panel_layout
        )
        .entered();

        info_span!("reset_loaded_project_state").in_scope(|| {
            self.reset_loaded_project_state();
        });
        info_span!("install_opened_project_state").in_scope(|| {
            self.project = Some(opened.project);
            self.archive = opened.archive;
            self.active_backup_path = opened.active_backup_path;
            self.recent_projects = opened.recent_projects;
        });
        info_span!("restore_panel_layout_state").in_scope(|| {
            self.restore_panel_layout_state();
        });
        info_span!("restore_backup_tree_view_state").in_scope(|| {
            self.restore_backup_tree_view_state();
        });
        info_span!("configure_decompression_queue").in_scope(|| {
            self.configure_queue_from_project();
            if self.archive.is_some() {
                self.reconcile_decompression_queue();
            }
        });
        info_span!("set_project_open_status_message").in_scope(|| {
            self.status_message = Some(opened.status_message);
        });
    }
}

impl eframe::App for HyperBackupUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_close_request(ctx);
        if self.shutting_down {
            return;
        }

        self.poll_frame_background_updates(ctx);
        if self.shutting_down {
            return;
        }

        self.process_frame_inputs(ctx);
        self.prepare_preview_candidates();
        self.build_frame_ui(ctx);
        if self.shutting_down {
            return;
        }

        #[cfg(feature = "tracy")]
        tracing::info!(message = "finished frame", tracy.frame_mark = true);

        self.finish_frame(ctx);
        if self.preview_load.pending_selection.is_some()
            || self.preview_load.hover_candidate.is_some()
            || self.preview_load.has_active_jobs()
            || self.file_types.loading
            || self.backup_tree_discovery.loading
            || self.persisted_tree_restore.loading
            || self.project_open.is_loading()
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cancel_background_workers();
    }
}

impl HyperBackupUiApp {
    fn begin_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }

        self.shutting_down = true;
        self.cancel_background_workers();
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|input| input.viewport().close_requested()) {
            info_span!("frame_handle_close_request").in_scope(|| {
                self.begin_shutdown();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            });
        }
    }

    fn poll_frame_background_updates(&mut self, ctx: &egui::Context) {
        info_span!("frame_poll_background_updates").in_scope(|| {
            self.poll_project_open();
            self.poll_preview_results(ctx);
            self.poll_backup_tree_discovery();
            self.poll_persisted_tree_restore();
            self.poll_file_types();
            self.poll_decompression_results();
        });
    }

    fn process_frame_inputs(&mut self, ctx: &egui::Context) {
        info_span!("frame_process_inputs").in_scope(|| {
            self.sync_backup_tree_flatten_discovery();
            self.handle_history_pointer_buttons(ctx);
            self.handle_random_selection_hotkey(ctx);
        });
    }

    fn prepare_preview_candidates(&mut self) {
        info_span!("frame_prepare_preview_candidates").in_scope(|| {
            self.preview_load.hover_seen_this_frame = false;
            self.preview_load.visible_candidates.clear();
        });
    }

    fn build_frame_ui(&mut self, ctx: &egui::Context) {
        info_span!("frame_build_ui").in_scope(|| {
            self.build_top_panel(ctx);
            self.build_status_panel(ctx);
            self.build_central_panel(ctx);
        });
    }

    fn build_top_panel(&mut self, ctx: &egui::Context) {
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
                        self.begin_shutdown();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
        });
    }

    fn build_status_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_panel").show(ctx, |ui| {
            if let Some(message) = &self.status_message {
                ui.label(message);
            } else {
                ui.label("Ready");
            }
        });
    }

    fn build_central_panel(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| match (&self.project, &self.archive) {
            (None, _) => draw_project_picker(ui, self),
            (Some(_), None) => draw_backup_picker(ui, self),
            (Some(project), Some(archive)) => {
                let _span = info_span!("frame_build_project_central_panel").entered();
                let mut actions = Vec::new();
                let queue_snapshot = self.queue.snapshot();
                let preview_work_snapshot = self.preview_load.work_queue_snapshot();
                let preview_target = self.preview_display_target();
                let preview_concurrent_loading_limit = self.preview_concurrent_loading_limit();
                let warming_preview_paths = self.preview_load.warming_paths();
                let cached_preview_paths = self.state.preview_cache().cached_result_paths();
                let mut behavior = HyperBackupUiBehavior::new(
                    archive,
                    &mut self.state,
                    Some(project.config()),
                    preview_concurrent_loading_limit,
                    Some(project.projection()),
                    Some(&queue_snapshot),
                    &preview_work_snapshot,
                    preview_target.as_ref(),
                    &warming_preview_paths,
                    &cached_preview_paths,
                    self.file_types.summary.as_ref(),
                    self.file_types.loading,
                    self.file_types.error.as_deref(),
                    self.backup_tree_discovery.loading,
                    &mut actions,
                );
                info_span!("frame_build_tiles_ui").in_scope(|| {
                    self.tree.ui(&mut behavior, ui);
                });
                info_span!("frame_apply_ui_actions").in_scope(|| {
                    self.apply_ui_actions(ctx, actions);
                });
                info_span!("frame_schedule_preview_work").in_scope(|| {
                    info_span!("frame_drive_hover_prefetch").in_scope(|| {
                        self.drive_hover_prefetch(ctx);
                    });
                    info_span!("frame_cancel_stale_preview_jobs").in_scope(|| {
                        self.cancel_stale_preview_jobs();
                    });
                    info_span!("frame_spawn_preview_jobs").in_scope(|| {
                        self.spawn_preview_jobs(ctx);
                    });
                });
            }
        });
    }

    fn finish_frame(&mut self, _ctx: &egui::Context) {
        info_span!("frame_persist_ui_state").in_scope(|| {
            self.persist_panel_layout_state();
            self.persist_backup_tree_view_state();
        });
        info_span!("frame_schedule_decompression_work").in_scope(|| {
            self.spawn_decompression_jobs();
        });
    }
}

#[derive(Debug, Default)]
struct ProjectOpenState {
    requested_path: Option<PathBuf>,
    progress: Option<ProjectOpenProgress>,
    receiver: Option<Receiver<ProjectOpenUpdate>>,
}

impl ProjectOpenState {
    fn is_loading(&self) -> bool {
        self.receiver.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProjectOpenProgress {
    step: u32,
    total_steps: u32,
    label: &'static str,
}

impl ProjectOpenProgress {
    const OPENING_PROJECT: Self = Self {
        step: 1,
        total_steps: 4,
        label: "Reading project metadata and replaying project events",
    };

    const OPENING_BACKUP: Self = Self {
        step: 2,
        total_steps: 4,
        label: "Opening the project's most recent backup",
    };

    const REFRESHING_RECENTS: Self = Self {
        step: 3,
        total_steps: 4,
        label: "Refreshing recent projects",
    };

    #[must_use]
    fn fraction(self) -> f32 {
        u32_to_f32(self.step) / u32_to_f32(self.total_steps)
    }
}

#[derive(Debug)]
enum ProjectOpenUpdate {
    Progress(ProjectOpenProgress),
    Completed(Box<Result<OpenedProjectState, String>>),
}

#[derive(Debug)]
struct OpenedProjectState {
    project: AnnicurationProject,
    archive: Option<BackupArchive>,
    active_backup_path: Option<PathBuf>,
    recent_projects: RecentProjectsFile,
    status_message: String,
}

#[derive(Debug)]
struct PreviewLoadState {
    pending_selection: Option<PendingPreviewSelection>,
    hover_candidate: Option<HoveredPreviewCandidate>,
    hover_seen_this_frame: bool,
    visible_candidates: BTreeMap<String, VisiblePreviewCandidate>,
    jobs: BTreeMap<String, PreviewJobHandle>,
    next_request_order: u64,
    result_sender: Sender<PreviewJobResult>,
    result_receiver: Receiver<PreviewJobResult>,
}

impl Default for PreviewLoadState {
    fn default() -> Self {
        let (result_sender, result_receiver) = mpsc::channel();
        Self {
            pending_selection: None,
            hover_candidate: None,
            hover_seen_this_frame: false,
            visible_candidates: BTreeMap::new(),
            jobs: BTreeMap::new(),
            next_request_order: 0,
            result_sender,
            result_receiver,
        }
    }
}

impl PreviewLoadState {
    fn work_queue_snapshot(&self) -> PreviewWorkQueueSnapshot {
        let mut rows = self
            .jobs
            .values()
            .map(|handle| PreviewWorkQueueRow {
                path: handle.request.path.clone(),
                entry: handle.request.entry.clone(),
                priority: handle.request.priority.into(),
                state: handle.state.into(),
                size: handle.request.entry.size,
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|row| {
            (
                match row.state {
                    PreviewWorkState::Running => 0_u8,
                    PreviewWorkState::Pending => 1,
                },
                Reverse(row.priority),
                Reverse(row.size),
                row.path.render(),
            )
        });
        let max_size = rows.iter().map(|row| row.size).max().unwrap_or(0);
        let running_count = rows
            .iter()
            .filter(|row| row.state == PreviewWorkState::Running)
            .count();
        let pending_count = rows.len().saturating_sub(running_count);
        PreviewWorkQueueSnapshot {
            rows,
            max_size,
            running_count,
            pending_count,
        }
    }
}

impl From<PreviewJobPriority> for PreviewWorkPriority {
    fn from(value: PreviewJobPriority) -> Self {
        match value {
            PreviewJobPriority::Visible => Self::Visible,
            PreviewJobPriority::Hover => Self::Hover,
            PreviewJobPriority::Selection => Self::Selection,
        }
    }
}

impl From<PreviewJobState> for PreviewWorkState {
    fn from(value: PreviewJobState) -> Self {
        match value {
            PreviewJobState::Pending => Self::Pending,
            PreviewJobState::Running => Self::Running,
        }
    }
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

#[derive(Debug, Default)]
struct PersistedTreeRestoreState {
    loading: bool,
    receiver: Option<Receiver<PersistedTreeRestoreUpdate>>,
    cancel: Option<CancellationFlag>,
    selected_paths: Vec<VirtualPath>,
}

#[derive(Debug, Clone)]
struct PendingPreviewSelection {
    view: TreeViewId,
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
    request_order: u64,
}

#[derive(Debug)]
struct PreviewJobResult {
    path: VirtualPath,
    result: LoadedPreviewResult,
    cancelled: bool,
}

#[derive(Debug)]
enum PersistedTreeRestoreUpdate {
    DirectoryLoading {
        path: VirtualPath,
    },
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

#[derive(Debug)]
struct DecompressionQueueState {
    projection: DecompressionQueueProjection,
    running: BTreeMap<PathBuf, RunningDecompressionJob>,
    completed: Vec<DecompressionJobSummary>,
    result_sender: Sender<DecompressionJobResult>,
    result_receiver: Receiver<DecompressionJobResult>,
    paused: bool,
    concurrency_limit: usize,
}

impl Default for DecompressionQueueState {
    fn default() -> Self {
        let (result_sender, result_receiver) = mpsc::channel();
        Self {
            projection: DecompressionQueueProjection::default(),
            running: BTreeMap::new(),
            completed: Vec::new(),
            result_sender,
            result_receiver,
            paused: false,
            concurrency_limit: 0,
        }
    }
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

    #[expect(
        clippy::too_many_lines,
        reason = "the UI action dispatcher centralizes stateful side effects for each action"
    )]
    fn apply_ui_actions(&mut self, ctx: &egui::Context, actions: Vec<HyperBackupUiAction>) {
        for action in actions {
            match action {
                HyperBackupUiAction::RequestSelection {
                    view,
                    path,
                    entry,
                    request,
                } => self.request_selection(ctx, view, path, entry, request),
                HyperBackupUiAction::ToggleExpanded { view, path } => {
                    self.toggle_tree_expanded(view, &path);
                }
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
                        self.status_message = Some(format!(
                            "Failed to add indication preset {indication}: {error}"
                        ));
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
                    if let Err(error) =
                        project.set_decompress_indication_enabled(&indication, enabled)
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
                        format!(
                            "{indication} will no longer sync into the project indicated directory"
                        )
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
                HyperBackupUiAction::SetPreviewConcurrentLoadingLimit(limit) => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    let normalized_limit = limit.min(64);
                    if let Err(error) =
                        project.set_preview_concurrent_loading_limit(normalized_limit)
                    {
                        self.status_message = Some(format!(
                            "Failed to update preview concurrent loading limit: {error}"
                        ));
                        return;
                    }
                    self.status_message = Some(if normalized_limit == 0 {
                        format!(
                            "Preview concurrent loading limit set to auto ({})",
                            self.preview_concurrent_loading_limit()
                        )
                    } else {
                        format!("Preview concurrent loading limit set to {normalized_limit}")
                    });
                }
                HyperBackupUiAction::DequeueDecompression(output_path) => {
                    if self.queue.projection.dequeue_output(&output_path).is_some() {
                        self.status_message = Some(format!("Dequeued {}", output_path.display()));
                    }
                }
                HyperBackupUiAction::SelectPreviewWorkItem { path, entry } => {
                    self.reveal_and_select_backup_tree_path(ctx, &path, &entry);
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

    fn preview_concurrent_loading_limit(&self) -> usize {
        self.project
            .as_ref()
            .map_or_else(max_running_preview_jobs, |project| {
                effective_preview_concurrent_loading_limit(
                    project.config().preview_concurrent_loading_limit,
                )
            })
    }

    fn request_selection(
        &mut self,
        _ctx: &egui::Context,
        view: TreeViewId,
        path: VirtualPath,
        entry: DirectoryEntry,
        request: SelectionRequest,
    ) {
        let _span = info_span!("request_preview_selection").entered();

        if entry.kind != EntryKind::File || request.toggle || request.range {
            self.apply_selection_now(view, &path, &entry, request);
            return;
        }

        if self.state.preview_cache().has_cached_result(&path) {
            self.apply_selection_now(view, &path, &entry, request);
            return;
        }

        if self.archive.is_none() {
            self.apply_selection_now(view, &path, &entry, request);
            return;
        }

        self.preview_load.pending_selection = Some(PendingPreviewSelection {
            view,
            path: path.clone(),
            entry,
            request,
        });
        self.state.backup_tree_mut().set_pending_selection(&path);
        self.enqueue_preview_request(path, PreviewJobPriority::Selection);
    }

    fn reveal_and_select_backup_tree_path(
        &mut self,
        _ctx: &egui::Context,
        path: &VirtualPath,
        entry: &DirectoryEntry,
    ) {
        let Some(archive) = self.archive.clone() else {
            return;
        };
        info_span!("reveal_preview_work_item_in_backup_tree").in_scope(|| {
            self.state
                .backup_tree_mut()
                .expand_loaded_ancestors(&archive, path);
            let visible_entries = self.state.backup_tree().visible_entries();
            self.state.backup_tree_mut().clear_pending_selection();
            self.state.backup_tree_mut().apply_selection(
                path,
                entry,
                SelectionRequest {
                    toggle: false,
                    range: false,
                },
                &visible_entries,
            );
            self.last_selection_view = TreeViewId::BackupTree;
            self.record_selection_history_event();
            self.record_tree_selection_event(TreeViewId::BackupTree);
        });
    }

    fn apply_selection_now(
        &mut self,
        view: TreeViewId,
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
        self.record_tree_selection_event(view);
    }

    fn poll_preview_results(&mut self, ctx: &egui::Context) {
        let () = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("poll_preview_results").entered();

            loop {
                match self.preview_load.result_receiver.try_recv() {
                    Ok(job_result) => self.handle_preview_result(ctx, job_result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.state.backup_tree_mut().clear_pending_selection();
                        self.preview_load.pending_selection = None;
                        self.status_message =
                            Some("Preview worker channel disconnected".to_string());
                        break;
                    }
                }
            }
        };
    }

    fn handle_preview_result(&mut self, ctx: &egui::Context, job_result: PreviewJobResult) {
        self.preview_load.jobs.remove(&job_result.path.render());
        let was_cancelled =
            job_result.cancelled || matches!(job_result.result, LoadedPreviewResult::Cancelled);

        self.state.preview_cache_mut().store_loaded_result(
            ctx,
            &job_result.path,
            job_result.result,
        );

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
        if was_cancelled {
            self.state.backup_tree_mut().clear_pending_selection();
            self.status_message = Some(format!(
                "Preview load cancelled for {}",
                pending.path.render()
            ));
            return;
        }
        self.apply_selection_now(pending.view, &pending.path, &pending.entry, pending.request);
    }

    fn toggle_tree_expanded(&mut self, view: TreeViewId, path: &VirtualPath) {
        let Some(archive) = self.archive.clone() else {
            return;
        };

        let was_expanded = self.state.backup_tree().is_expanded(path);
        self.state.backup_tree_mut().toggle_expanded(&archive, path);
        let is_expanded = self.state.backup_tree().is_expanded(path);
        if was_expanded == is_expanded {
            return;
        }

        let Some(project) = self.project.as_mut() else {
            return;
        };
        let result = if is_expanded {
            project.record_tree_view_expanded(view.event_view_id(), path)
        } else {
            project.record_tree_view_collapsed(view.event_view_id(), path)
        };
        if let Err(error) = result {
            self.status_message = Some(format!("Failed to persist tree expansion: {error}"));
        }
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

        self.preview_load
            .visible_candidates
            .insert(path.render(), VisiblePreviewCandidate { path, entry });
    }

    fn drive_hover_prefetch(&mut self, ctx: &egui::Context) {
        if !self.preview_load.hover_seen_this_frame {
            self.preview_load.hover_candidate = None;
            return;
        }

        let Some(candidate) = self.preview_load.hover_candidate.clone() else {
            return;
        };
        if self
            .state
            .preview_cache()
            .has_cached_result(&candidate.path)
        {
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
                handle.request_order = self.preview_load.next_request_order;
                self.preview_load.next_request_order += 1;
            }
            handle.request.entry = entry;
            return;
        }

        let request_order = self.preview_load.next_request_order;
        self.preview_load.next_request_order += 1;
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
                request_order,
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

        let max_running_preview_jobs = self.preview_concurrent_loading_limit();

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
        if running >= max_running_preview_jobs {
            return;
        }

        let max_texture_side = ctx.input(|input| input.max_texture_side);
        let mut pending_paths = self
            .preview_load
            .jobs
            .iter()
            .filter(|(_, handle)| handle.state == PreviewJobState::Pending)
            .map(|(path, handle)| (path.clone(), handle.request.priority, handle.request_order))
            .collect::<Vec<_>>();
        pending_paths.sort_by_key(|entry| (Reverse(entry.1), entry.2));

        let capacity = max_running_preview_jobs.saturating_sub(running);
        let () = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("spawn_preview_jobs").entered();

            for (path, _, _) in pending_paths.into_iter().take(capacity) {
                let Some(handle) = self.preview_load.jobs.get_mut(&path) else {
                    continue;
                };
                let request = handle.request.clone();
                let cancel = handle.cancel.clone();
                handle.state = PreviewJobState::Running;

                let worker_archive = archive.clone();
                let result_sender = self.preview_load.result_sender.clone();
                self.background_runtime.spawn(move || {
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
                    let _ = result_sender.send(PreviewJobResult {
                        path: request.path,
                        cancelled: cancel.is_cancelled(),
                        result,
                    });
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

    fn start_restore_backup_tree_view_state(&mut self) {
        let (Some(project), Some(archive)) = (self.project.as_ref(), self.archive.clone()) else {
            return;
        };

        let expanded_paths = project
            .projection()
            .tree_view_state(BACKUP_TREE_VIEW_ID)
            .map(|state| state.expanded_paths().iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let selected_paths = if let Some(selection) = project.projection().latest_tree_selection() {
            self.last_selection_view = TreeViewId::from_event_view_id(selection.view_id())
                .unwrap_or(TreeViewId::BackupTree);
            selection
                .selected_paths()
                .iter()
                .filter_map(|path| VirtualPath::default().resolve(path).ok())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let restore_paths = persisted_tree_restore_paths(&expanded_paths, &selected_paths);
        let scroll_offset_y = u32_to_f32(project.config().ui_state.backup_tree_scroll_offset_px);
        self.state
            .backup_tree_mut()
            .prepare_async_restore(&restore_paths, scroll_offset_y);
        self.state
            .backup_tree_mut()
            .ensure_loaded(&archive, &VirtualPath::default());
        self.persisted_tree_restore.selected_paths = selected_paths;
        if let Some(selected_path) = self.persisted_tree_restore.selected_paths.last() {
            self.state
                .backup_tree_mut()
                .set_pending_selection(selected_path);
            let _ = self.try_restore_pending_tree_selection();
        }

        if restore_paths.is_empty() {
            return;
        }

        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationFlag::default();
        self.persisted_tree_restore.loading = true;
        self.persisted_tree_restore.receiver = Some(receiver);
        self.persisted_tree_restore.cancel = Some(cancel.clone());
        thread::spawn(move || {
            restore_expanded_tree_paths_in_background(archive, restore_paths, sender, cancel);
        });
    }

    fn poll_persisted_tree_restore(&mut self) {
        let mut finished = false;
        loop {
            let next_update = {
                let Some(receiver) = self.persisted_tree_restore.receiver.as_ref() else {
                    return;
                };
                receiver.try_recv()
            };

            match next_update {
                Ok(PersistedTreeRestoreUpdate::DirectoryLoading { path }) => {
                    self.state.backup_tree_mut().mark_directory_loading(&path);
                }
                Ok(PersistedTreeRestoreUpdate::DirectoryLoaded { path, entries }) => {
                    self.state
                        .backup_tree_mut()
                        .apply_directory_load_result(&path, Ok(entries));
                    self.state.backup_tree_mut().mark_directory_restored(&path);
                    let _ = self.try_restore_pending_tree_selection();
                }
                Ok(PersistedTreeRestoreUpdate::DirectoryFailed { path, error }) => {
                    self.state
                        .backup_tree_mut()
                        .apply_directory_load_result(&path, Err(error));
                    self.state
                        .backup_tree_mut()
                        .mark_directory_restore_failed(&path);
                    let _ = self.try_restore_pending_tree_selection();
                }
                Ok(PersistedTreeRestoreUpdate::Finished) | Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        if finished {
            self.persisted_tree_restore.loading = false;
            self.persisted_tree_restore.receiver = None;
            self.persisted_tree_restore.cancel = None;
            if !self.try_restore_pending_tree_selection()
                && self.preview_load.pending_selection.is_none()
            {
                self.state.backup_tree_mut().clear_pending_selection();
            }
            self.persisted_tree_restore.selected_paths.clear();
            self.state.backup_tree_mut().finish_async_restore();
        }
    }

    fn cancel_persisted_tree_restore(&mut self) {
        if let Some(cancel) = self.persisted_tree_restore.cancel.take() {
            cancel.cancel();
        }
        self.persisted_tree_restore.loading = false;
        self.persisted_tree_restore.receiver = None;
        self.persisted_tree_restore.selected_paths.clear();
        self.state.backup_tree_mut().finish_async_restore();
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
            && self
                .selection_history
                .events
                .get(cursor)
                .is_some_and(|event| event.entries == entries)
        {
            return;
        }

        if let Some(cursor) = self.selection_history.cursor {
            self.selection_history.events.truncate(cursor + 1);
        }
        self.selection_history
            .events
            .push(SelectionHistoryEvent { entries });
        self.selection_history.cursor = self.selection_history.events.len().checked_sub(1);
    }

    fn handle_history_pointer_buttons(&mut self, ctx: &egui::Context) {
        let go_back = ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Extra1));
        let go_forward =
            ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Extra2));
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
        self.state
            .backup_tree_mut()
            .restore_selection(&event.entries);
        self.state.backup_tree_mut().clear_pending_selection();
        self.preview_load.pending_selection = None;
        self.record_tree_selection_event(self.last_selection_view);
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
            TreeViewId::BackupTree,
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
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let expanded_path_count = project
            .projection()
            .tree_view_state(BACKUP_TREE_VIEW_ID)
            .map_or(0, |state| state.expanded_paths().len());
        let scroll_offset_y = u32_to_f32(project.config().ui_state.backup_tree_scroll_offset_px);
        let _span = info_span!(
            "restore_backup_tree_view_state_inner",
            expanded_path_count,
            scroll_offset_y
        )
        .entered();
        self.start_restore_backup_tree_view_state();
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

        let scroll_offset_px = f32_to_u32(self.state.backup_tree().scroll_offset_y());
        if let Err(error) = project.set_backup_tree_scroll_offset_px(scroll_offset_px) {
            self.status_message = Some(format!("Failed to persist tree view state: {error}"));
        }
    }

    fn try_restore_pending_tree_selection(&mut self) -> bool {
        if self.preview_load.pending_selection.is_some() {
            return false;
        }

        if self.persisted_tree_restore.selected_paths.is_empty() {
            return false;
        }
        let restored = self
            .state
            .backup_tree_mut()
            .restore_selection_paths(&self.persisted_tree_restore.selected_paths);
        if restored == 0 {
            return false;
        }
        if self
            .persisted_tree_restore
            .selected_paths
            .last()
            .is_some_and(|path| self.state.backup_tree().is_selected(path))
        {
            self.state.backup_tree_mut().clear_pending_selection();
        }
        true
    }

    fn record_tree_selection_event(&mut self, view: TreeViewId) {
        self.last_selection_view = view;
        let Some(project) = self.project.as_mut() else {
            return;
        };

        let selected_paths = self
            .state
            .backup_tree()
            .selected_entries()
            .into_iter()
            .map(|entry| entry.path().clone())
            .collect::<Vec<_>>();
        if let Err(error) = project.record_tree_selection(view.event_view_id(), &selected_paths) {
            self.status_message = Some(format!("Failed to persist selection state: {error}"));
        }
    }
    fn reconcile_decompression_queue(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let _span = info_span!("reconcile_decompression_queue").entered();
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
            let result_sender = self.queue.result_sender.clone();
            self.background_runtime.spawn(move || {
                let result = ensure_decompressed_output_cancellable(&archive, &request, || {
                    cancel.is_cancelled()
                });
                let _ = result_sender.send(DecompressionJobResult { request, result });
            });
        }
    }

    fn poll_decompression_results(&mut self) {
        loop {
            match self.queue.result_receiver.try_recv() {
                Ok(job_result) => self.handle_decompression_result(job_result),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.status_message =
                        Some("Decompression worker channel disconnected".to_string());
                    break;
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

fn persisted_tree_restore_paths(
    expanded_paths: &[String],
    _selected_paths: &[VirtualPath],
) -> Vec<String> {
    expanded_paths
        .iter()
        .filter(|path| path.as_str() != "/")
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

impl TreeViewId {
    fn event_view_id(self) -> &'static str {
        match self {
            Self::BackupTree => BACKUP_TREE_VIEW_ID,
            Self::IndicatedItems => INDICATED_ITEMS_VIEW_ID,
        }
    }

    fn from_event_view_id(view_id: &str) -> Option<Self> {
        match view_id {
            BACKUP_TREE_VIEW_ID => Some(Self::BackupTree),
            INDICATED_ITEMS_VIEW_ID => Some(Self::IndicatedItems),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PreviewCancellationToken;
    use super::PreviewJobHandle;
    use super::PreviewJobPriority;
    use super::PreviewJobRequest;
    use super::PreviewJobState;
    use super::PreviewLoadState;
    use super::persisted_tree_restore_paths;
    use crate::hyper::VirtualPath;
    use crate::hyper::{DirectoryEntry, EntryKind};

    #[test]
    fn persisted_tree_restore_paths_does_not_reexpand_selection_ancestors() {
        let selected = VirtualPath::default()
            .resolve("/photos/trip/pic.jpg")
            .expect("selected path should resolve");

        let restore_paths = persisted_tree_restore_paths(&[], &[selected]);

        assert!(restore_paths.is_empty());
    }

    #[test]
    fn persisted_tree_restore_paths_keeps_explicitly_expanded_directories() {
        let selected = VirtualPath::default()
            .resolve("/photos/trip/pic.jpg")
            .expect("selected path should resolve");

        let restore_paths = persisted_tree_restore_paths(&["/photos".to_string()], &[selected]);

        assert_eq!(restore_paths, ["/photos"]);
    }

    #[test]
    fn warming_paths_keeps_hover_promoted_jobs_visible_as_queued() {
        let path = VirtualPath::default()
            .resolve("/photos/trip/pic.jpg")
            .expect("path should resolve");
        let rendered = path.render();
        let mut preview_load = PreviewLoadState::default();
        preview_load.jobs.insert(
            rendered.clone(),
            PreviewJobHandle {
                request: PreviewJobRequest {
                    path,
                    entry: DirectoryEntry {
                        name: "pic.jpg".to_string(),
                        kind: EntryKind::File,
                        size: 0,
                        off_virtual_file: None,
                        name_id: None,
                    },
                    priority: PreviewJobPriority::Hover,
                },
                state: PreviewJobState::Pending,
                cancel: PreviewCancellationToken::new(),
                request_order: 0,
            },
        );

        let warming = preview_load.warming_paths();

        assert_eq!(warming, [rendered].into_iter().collect());
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "background worker entry points take owned values for thread lifetimes"
)]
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
        if directories_scanned == 1 || directories_scanned.is_multiple_of(32) {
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

fn build_file_type_summary(total_files: u64, counts: &BTreeMap<String, u64>) -> FileTypeSummary {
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

#[expect(
    clippy::needless_pass_by_value,
    reason = "background worker entry points take owned values for thread lifetimes"
)]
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

#[expect(
    clippy::needless_pass_by_value,
    reason = "background worker entry points take owned values for thread lifetimes"
)]
fn restore_expanded_tree_paths_in_background(
    archive: BackupArchive,
    expanded_paths: Vec<String>,
    sender: mpsc::Sender<PersistedTreeRestoreUpdate>,
    cancel: CancellationFlag,
) {
    let root = VirtualPath::default();
    let mut loaded_directories = BTreeMap::<String, Vec<DirectoryEntry>>::new();
    let root_entries = match archive.list_directory(&root) {
        Ok(entries) => entries,
        Err(error) => {
            let _ = sender.send(PersistedTreeRestoreUpdate::DirectoryFailed {
                path: root,
                error: error.to_string(),
            });
            let _ = sender.send(PersistedTreeRestoreUpdate::Finished);
            return;
        }
    };
    loaded_directories.insert("/".to_string(), root_entries);

    let mut sorted_paths = expanded_paths;
    sorted_paths.sort_by_key(|path| path.matches('/').count());

    for rendered_path in sorted_paths {
        if cancel.is_cancelled() {
            let _ = sender.send(PersistedTreeRestoreUpdate::Finished);
            return;
        }

        let trimmed = rendered_path.trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }

        let mut current = VirtualPath::default();
        for component in trimmed.split('/') {
            if cancel.is_cancelled() {
                let _ = sender.send(PersistedTreeRestoreUpdate::Finished);
                return;
            }
            if component.is_empty() {
                continue;
            }

            let Some(entries) = loaded_directories.get(&current.render()) else {
                break;
            };
            let Some(child_entry) = find_directory_entry(entries, component) else {
                break;
            };
            let Ok(next) = current.resolve(component) else {
                break;
            };
            let next_key = next.render();
            let is_target_path = next_key == rendered_path;

            if let std::collections::btree_map::Entry::Vacant(entry) =
                loaded_directories.entry(next_key)
            {
                if is_target_path
                    && sender
                        .send(PersistedTreeRestoreUpdate::DirectoryLoading { path: next.clone() })
                        .is_err()
                {
                    return;
                }

                let load_result = if current == root || child_entry.name_id().is_none() {
                    archive.list_directory(&next)
                } else {
                    archive.list_directory_from_entry(&next, &child_entry)
                };

                match load_result {
                    Ok(entries) => {
                        entry.insert(entries.clone());
                        if is_target_path
                            && sender
                                .send(PersistedTreeRestoreUpdate::DirectoryLoaded {
                                    path: next.clone(),
                                    entries,
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        if is_target_path
                            && sender
                                .send(PersistedTreeRestoreUpdate::DirectoryFailed {
                                    path: next.clone(),
                                    error: error.to_string(),
                                })
                                .is_err()
                        {
                            return;
                        }
                        break;
                    }
                }
            }

            current = next;
        }
    }

    let _ = sender.send(PersistedTreeRestoreUpdate::Finished);
}

fn find_directory_entry(
    entries: &[DirectoryEntry],
    requested_name: &str,
) -> Option<DirectoryEntry> {
    if let Some(entry) = entries.iter().find(|entry| entry.name == requested_name) {
        return Some(entry.clone());
    }

    let mut case_insensitive_matches = entries
        .iter()
        .filter(|entry| entry.name.eq_ignore_ascii_case(requested_name));
    let first_match = case_insensitive_matches.next()?.clone();
    if case_insensitive_matches.next().is_some() {
        return None;
    }

    Some(first_match)
}

fn visible_backup_tree_entries(
    tree_state: &crate::ui::state::BackupTreeState,
) -> Vec<VisibleTreeEntry> {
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
            .filter(|(_, handle)| !handle.cancel.is_cancelled())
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
    ui.add_enabled_ui(!app.project_open.is_loading(), |ui| {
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
    });

    if let Some(progress) = app.project_open.progress {
        ui.add_space(8.0);
        ui.group(|ui| {
            ui.label(app.project_open.requested_path.as_ref().map_or_else(
                || "Opening project".to_string(),
                |path| format!("Opening {}", path.display()),
            ));
            ui.small(progress.label);
            ui.add(
                egui::ProgressBar::new(progress.fraction())
                    .show_percentage()
                    .animate(true),
            );
        });
    }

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
                let clicked = ui
                    .add_enabled(
                        !app.project_open.is_loading(),
                        egui::Button::new(recent.path.display().to_string()),
                    )
                    .clicked();
                if clicked {
                    app.open_project(&recent.path);
                }
                ui.small(format!("Last opened: {}", recent.last_opened_at));
            }
        });
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "background worker entry points take owned values for thread lifetimes"
)]
fn open_project_in_background(requested_path: PathBuf, sender: mpsc::Sender<ProjectOpenUpdate>) {
    let _span = info_span!(
        "open_project",
        project_path = %requested_path.display()
    )
    .entered();

    let _ = sender.send(ProjectOpenUpdate::Progress(
        ProjectOpenProgress::OPENING_PROJECT,
    ));
    let mut project = match info_span!("open_annicuration_project")
        .in_scope(|| AnnicurationProject::open(&requested_path))
    {
        Ok(project) => project,
        Err(error) => {
            let _ = sender.send(ProjectOpenUpdate::Completed(Box::new(Err(format!(
                "Failed to open project: {error}"
            )))));
            return;
        }
    };

    let mut active_backup_path = None;
    let mut archive = None;
    let mut status_message = format!("Opened project {}", project.home().display());

    if let Some(last_active_backup) = project.config().last_active_backup.clone() {
        let _ = sender.send(ProjectOpenUpdate::Progress(
            ProjectOpenProgress::OPENING_BACKUP,
        ));
        match info_span!(
            "open_recent_backup",
            backup_path = %last_active_backup.display()
        )
        .in_scope(|| {
            project
                .record_backup_opened(&last_active_backup)
                .and_then(|canonical| {
                    BackupArchive::open(&canonical).map(|archive| (canonical, archive))
                })
        }) {
            Ok((canonical, opened_archive)) => {
                status_message = format!(
                    "Opened project {} and restored backup {}",
                    project.home().display(),
                    canonical.display()
                );
                active_backup_path = Some(canonical);
                archive = Some(opened_archive);
            }
            Err(error) => {
                status_message = format!(
                    "Opened project {}, but failed to open backup: {error}",
                    project.home().display()
                );
            }
        }
    }

    let _ = sender.send(ProjectOpenUpdate::Progress(
        ProjectOpenProgress::REFRESHING_RECENTS,
    ));
    let recent_projects = info_span!("refresh_recent_projects").in_scope(|| {
        let mut status_suffix = None;
        if let Err(error) = record_recent_project(&APP_HOME, project.home()) {
            status_suffix = Some(format!("Recents update failed: {error}"));
        }
        let recent_projects = read_recent_projects(&APP_HOME).unwrap_or_default();
        if let Some(suffix) = status_suffix {
            status_message = format!("{status_message}. {suffix}");
        }
        recent_projects
    });

    let _ = sender.send(ProjectOpenUpdate::Completed(Box::new(Ok(
        OpenedProjectState {
            project,
            archive,
            active_backup_path,
            recent_projects,
            status_message,
        },
    ))));
}

fn u32_to_f32(value: u32) -> f32 {
    value.to_string().parse::<f32>().unwrap_or(f32::MAX)
}

fn f32_to_u32(value: f32) -> u32 {
    value
        .round()
        .max(0.0)
        .to_string()
        .parse::<u32>()
        .unwrap_or(u32::MAX)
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
