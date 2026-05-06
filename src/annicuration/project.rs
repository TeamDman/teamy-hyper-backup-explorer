use crate::hyper::VirtualPath;
use crate::paths::AppHome;
use chrono::Utc;
use eyre::Context;
use eyre::Result;
use eyre::bail;
use eyre::ensure;
use facet::Facet;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use tracing::info_span;

const PROJECT_CONFIG_FILE: &str = "project.json";
const PROJECT_EVENTS_FILE: &str = "events.ndjson";
const RECENT_PROJECTS_FILE: &str = "recent-projects.json";
const INDICATED_DIR: &str = "indicated";
const PROJECT_SCHEMA_VERSION: u32 = 1;
const DEFAULT_PREVIEW_CACHE_LIMIT_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_PREVIEW_CONCURRENT_LOADING_LIMIT: usize = 0;
const DEFAULT_DECOMPRESSION_CONCURRENCY_LIMIT: usize = 2;
const DEFAULT_MAX_RECENT_PROJECTS: usize = 20;

pub const BACKUP_TREE_VIEW_ID: &str = "tree";
pub const INDICATED_ITEMS_VIEW_ID: &str = "indicated";

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct AnnicurationProjectConfig {
    pub schema_version: u32,
    pub name: String,
    pub created_at: String,
    pub last_active_backup: Option<PathBuf>,
    pub recent_backups: Vec<PathBuf>,
    pub indication_presets: Vec<String>,
    pub decompress_indications: Vec<String>,
    pub preview_cache_limit_bytes: usize,
    #[facet(default)]
    pub preview_concurrent_loading_limit: usize,
    pub decompression_concurrency_limit: usize,
    #[facet(default)]
    pub ui_state: AnnicurationProjectUiState,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq, Default)]
pub struct AnnicurationProjectUiState {
    pub backup_tree_scroll_offset_px: u32,
    pub panel_layout: Option<AnnicurationPanelLayoutNode>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct AnnicurationPanelLayoutNode {
    pub variant: String,
    pub pane: Option<String>,
    pub kind: Option<String>,
    pub children: Option<Vec<AnnicurationPanelLayoutNode>>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq, Default)]
pub struct RecentProjectsFile {
    pub recent_projects: Vec<RecentProjectEntry>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct RecentProjectEntry {
    pub path: PathBuf,
    pub last_opened_at: String,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
struct PersistedAnnicurationProjectConfig {
    schema_version: u32,
    name: String,
    created_at: String,
    last_active_backup: Option<String>,
    recent_backups: Vec<String>,
    indication_presets: Vec<String>,
    decompress_indications: Vec<String>,
    preview_cache_limit_bytes: usize,
    #[facet(default)]
    preview_concurrent_loading_limit: usize,
    decompression_concurrency_limit: usize,
    #[facet(default)]
    ui_state: AnnicurationProjectUiState,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq, Default)]
struct PersistedRecentProjectsFile {
    recent_projects: Vec<PersistedRecentProjectEntry>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
struct PersistedRecentProjectEntry {
    path: String,
    last_opened_at: String,
}

#[repr(u8)]
#[derive(Facet, Debug, Clone, PartialEq, Eq)]
#[facet(tag = "kind", rename_all = "snake_case")]
enum PersistedProjectEvent {
    ProjectCreated {
        occurred_at: String,
        schema_version: u32,
        project_name: String,
    },
    BackupOpened {
        occurred_at: String,
        source_bkpi_path: String,
    },
    IndicationPresetAdded {
        occurred_at: String,
        indication: String,
    },
    IndicationPresetRemoved {
        occurred_at: String,
        indication: String,
    },
    IndicationPresetRenamed {
        occurred_at: String,
        old_indication: String,
        new_indication: String,
    },
    DecompressIndicationAdded {
        occurred_at: String,
        indication: String,
    },
    DecompressIndicationRemoved {
        occurred_at: String,
        indication: String,
    },
    IndicationChanged {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        polarity: IndicationPolarity,
        source_bkpi_path: String,
    },
    IndicationCleared {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: String,
    },
    EnsureDecompressed {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: String,
        output_path: String,
        bytes_copied: u64,
    },
    EnsureDecompressedFailed {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: String,
        output_path: String,
        error: String,
    },
    TreeViewExpanded {
        occurred_at: String,
        view_id: String,
        virtual_path: String,
    },
    TreeViewCollapsed {
        occurred_at: String,
        view_id: String,
        virtual_path: String,
    },
    TreeSelectionChanged {
        occurred_at: String,
        view_id: String,
        selected_virtual_paths: Vec<String>,
    },
}

#[derive(Debug)]
pub struct AnnicurationProject {
    home: PathBuf,
    config: AnnicurationProjectConfig,
    event_log: EventLog,
    projection: EventProjection,
}

#[repr(u8)]
#[derive(Facet, Debug, Clone, PartialEq, Eq)]
#[facet(tag = "kind", rename_all = "snake_case")]
pub enum ProjectEvent {
    ProjectCreated {
        occurred_at: String,
        schema_version: u32,
        project_name: String,
    },
    BackupOpened {
        occurred_at: String,
        source_bkpi_path: PathBuf,
    },
    IndicationPresetAdded {
        occurred_at: String,
        indication: String,
    },
    IndicationPresetRemoved {
        occurred_at: String,
        indication: String,
    },
    IndicationPresetRenamed {
        occurred_at: String,
        old_indication: String,
        new_indication: String,
    },
    DecompressIndicationAdded {
        occurred_at: String,
        indication: String,
    },
    DecompressIndicationRemoved {
        occurred_at: String,
        indication: String,
    },
    IndicationChanged {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        polarity: IndicationPolarity,
        source_bkpi_path: PathBuf,
    },
    IndicationCleared {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: PathBuf,
    },
    EnsureDecompressed {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: PathBuf,
        output_path: PathBuf,
        bytes_copied: u64,
    },
    EnsureDecompressedFailed {
        occurred_at: String,
        virtual_path: String,
        indication: String,
        source_bkpi_path: PathBuf,
        output_path: PathBuf,
        error: String,
    },
    TreeViewExpanded {
        occurred_at: String,
        view_id: String,
        virtual_path: String,
    },
    TreeViewCollapsed {
        occurred_at: String,
        view_id: String,
        virtual_path: String,
    },
    TreeSelectionChanged {
        occurred_at: String,
        view_id: String,
        selected_virtual_paths: Vec<String>,
    },
}

#[repr(u8)]
#[derive(Facet, Debug, Clone, Copy, PartialEq, Eq)]
#[facet(rename_all = "snake_case")]
pub enum IndicationPolarity {
    Applied,
    Negated,
}

#[derive(Debug, Default, Clone)]
pub struct EventProjection {
    latest_indications: BTreeMap<String, BTreeMap<String, ProjectedIndication>>,
    events_by_virtual_path: BTreeMap<String, Vec<ProjectEvent>>,
    tree_views: BTreeMap<String, ProjectedTreeViewState>,
    latest_tree_selection: Option<ProjectedTreeSelectionState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectedTreeViewState {
    expanded_paths: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedTreeSelectionState {
    view_id: String,
    selected_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedIndication {
    pub display_indication: String,
    pub polarity: IndicationPolarity,
    pub occurred_at: String,
    pub source_bkpi_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureDecompressedRequest {
    pub virtual_path: VirtualPath,
    pub indication: String,
    pub output_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureDecompressedOutcome {
    pub virtual_path: VirtualPath,
    pub indication: String,
    pub output_path: PathBuf,
    pub bytes_copied: u64,
}

#[derive(Debug)]
pub struct EventLog {
    path: PathBuf,
    writer: BufWriter<File>,
}

#[derive(Debug)]
pub struct EventWriteScope<'a> {
    event_log: &'a mut EventLog,
    pending: Vec<ProjectEvent>,
}

impl AnnicurationProjectConfig {
    #[must_use]
    pub fn default_for_home(home: &Path) -> Self {
        Self {
            schema_version: PROJECT_SCHEMA_VERSION,
            name: home
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or("annicuration-project")
                .to_string(),
            created_at: now_timestamp(),
            last_active_backup: None,
            recent_backups: Vec::new(),
            indication_presets: vec!["keep".to_string(), "skip".to_string(), "maybe".to_string()],
            decompress_indications: vec!["keep".to_string()],
            preview_cache_limit_bytes: DEFAULT_PREVIEW_CACHE_LIMIT_BYTES,
            preview_concurrent_loading_limit: DEFAULT_PREVIEW_CONCURRENT_LOADING_LIMIT,
            decompression_concurrency_limit: DEFAULT_DECOMPRESSION_CONCURRENCY_LIMIT,
            ui_state: AnnicurationProjectUiState::default(),
        }
    }
}

impl AnnicurationProject {
    /// # Errors
    ///
    /// This function will return an error if the project cannot be created, if
    /// the directory is unsafe to initialize, or if default files cannot be written.
    pub fn create(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path)
            .wrap_err_with(|| format!("Failed to create project directory {}", path.display()))?;
        let home = canonicalize_existing_dir(path)?;
        let config_path = home.join(PROJECT_CONFIG_FILE);
        if config_path.exists() {
            bail!("Project {} already has a project.json", home.display());
        }
        ensure_directory_is_empty_or_projectless(&home)?;
        let config = AnnicurationProjectConfig::default_for_home(&home);
        create_project_dirs(&home)?;
        write_project_config(&config_path, &config)?;

        let mut event_log = EventLog::open(home.join(PROJECT_EVENTS_FILE))?;
        let created = ProjectEvent::ProjectCreated {
            occurred_at: now_timestamp(),
            schema_version: PROJECT_SCHEMA_VERSION,
            project_name: config.name.clone(),
        };
        event_log.write_and_flush(&created)?;
        let mut projection = EventProjection::default();
        projection.apply(&created);

        Ok(Self {
            home,
            config,
            event_log,
            projection,
        })
    }

    /// # Errors
    ///
    /// This function will return an error if the project config or event log is
    /// missing, malformed, or incompatible.
    pub fn open(path: &Path) -> Result<Self> {
        let _span = info_span!("open_annicuration_project", path = %path.display()).entered();
        let home = canonicalize_existing_dir(path)?;
        let config_path = home.join(PROJECT_CONFIG_FILE);
        let mut config = read_project_config(&config_path)?;
        ensure!(
            config.schema_version == PROJECT_SCHEMA_VERSION,
            "Unsupported project schema version {} in {}",
            config.schema_version,
            config_path.display()
        );
        validate_indication_list(&config.indication_presets)?;
        validate_indication_list(&config.decompress_indications)?;
        create_project_dirs(&home)?;

        let events_path = home.join(PROJECT_EVENTS_FILE);
        let projection = info_span!("replay_project_events").in_scope(|| {
            let events = read_events(&events_path)?;
            replay_config_events(&mut config, &events);
            validate_indication_list(&config.indication_presets)?;
            validate_indication_list(&config.decompress_indications)?;
            let mut projection = EventProjection::default();
            for event in &events {
                projection.apply(event);
            }
            Ok::<_, eyre::Report>(projection)
        })?;
        let event_log = EventLog::open(events_path)?;
        Ok(Self {
            home,
            config,
            event_log,
            projection,
        })
    }

    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    #[must_use]
    pub fn config(&self) -> &AnnicurationProjectConfig {
        &self.config
    }

    #[must_use]
    pub fn projection(&self) -> &EventProjection {
        &self.projection
    }

    /// # Errors
    ///
    /// This function will return an error if the event cannot be appended or flushed.
    pub fn append_event(&mut self, event: &ProjectEvent) -> Result<()> {
        self.event_log.write_and_flush(event)?;
        self.projection.apply(event);
        Ok(())
    }

    /// # Errors
    ///
    /// This function will return an error if any event cannot be written or the
    /// final flush fails.
    pub fn append_events_scoped(
        &mut self,
        write_events: impl FnOnce(&mut EventWriteScope<'_>) -> Result<()>,
    ) -> Result<()> {
        let events = self.event_log.write_scope(write_events)?;
        for event in &events {
            self.projection.apply(event);
        }
        Ok(())
    }

    /// # Errors
    ///
    /// This function will return an error if the backup path cannot be canonicalized
    /// or if the project config/event log cannot be updated.
    pub fn record_backup_opened(&mut self, bkpi_path: &Path) -> Result<PathBuf> {
        let canonical = canonicalize_existing_file(bkpi_path)?;
        self.config.last_active_backup = Some(canonical.clone());
        upsert_recent_path(&mut self.config.recent_backups, canonical.clone());
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        self.append_event(&ProjectEvent::BackupOpened {
            occurred_at: now_timestamp(),
            source_bkpi_path: canonical.clone(),
        })?;
        Ok(canonical)
    }

    /// # Errors
    ///
    /// This function will return an error if project config persistence fails.
    pub fn set_backup_tree_scroll_offset_px(&mut self, scroll_offset_px: u32) -> Result<bool> {
        if self.config.ui_state.backup_tree_scroll_offset_px == scroll_offset_px {
            return Ok(false);
        }

        self.config.ui_state.backup_tree_scroll_offset_px = scroll_offset_px;
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if `view_id` is invalid or event persistence fails.
    pub fn record_tree_view_expanded(
        &mut self,
        view_id: &str,
        virtual_path: &VirtualPath,
    ) -> Result<bool> {
        validate_tree_view_id(view_id)?;
        let rendered_path = virtual_path.render();
        if rendered_path == "/" {
            return Ok(false);
        }
        if self
            .projection
            .tree_view_state(view_id)
            .is_some_and(|state| state.is_expanded(&rendered_path))
        {
            return Ok(false);
        }

        self.append_event(&ProjectEvent::TreeViewExpanded {
            occurred_at: now_timestamp(),
            view_id: view_id.to_string(),
            virtual_path: rendered_path,
        })?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if `view_id` is invalid or event persistence fails.
    pub fn record_tree_view_collapsed(
        &mut self,
        view_id: &str,
        virtual_path: &VirtualPath,
    ) -> Result<bool> {
        validate_tree_view_id(view_id)?;
        let rendered_path = virtual_path.render();
        if rendered_path == "/" {
            return Ok(false);
        }
        if !self
            .projection
            .tree_view_state(view_id)
            .is_some_and(|state| state.is_expanded(&rendered_path))
        {
            return Ok(false);
        }

        self.append_event(&ProjectEvent::TreeViewCollapsed {
            occurred_at: now_timestamp(),
            view_id: view_id.to_string(),
            virtual_path: rendered_path,
        })?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if `view_id` is invalid or event persistence fails.
    pub fn record_tree_selection(
        &mut self,
        view_id: &str,
        selected_paths: &[VirtualPath],
    ) -> Result<bool> {
        validate_tree_view_id(view_id)?;
        let selected_virtual_paths = dedup_virtual_path_strings(
            selected_paths
                .iter()
                .map(VirtualPath::render)
                .collect::<Vec<_>>(),
        );
        if self
            .projection
            .latest_tree_selection()
            .is_some_and(|state| {
                state.view_id() == view_id && state.selected_paths() == selected_virtual_paths
            })
        {
            return Ok(false);
        }

        self.append_event(&ProjectEvent::TreeSelectionChanged {
            occurred_at: now_timestamp(),
            view_id: view_id.to_string(),
            selected_virtual_paths,
        })?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if project config persistence fails.
    pub fn set_preview_concurrent_loading_limit(&mut self, limit: usize) -> Result<bool> {
        if self.config.preview_concurrent_loading_limit == limit {
            return Ok(false);
        }

        self.config.preview_concurrent_loading_limit = limit;
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if project config persistence fails.
    pub fn set_panel_layout(
        &mut self,
        panel_layout: Option<AnnicurationPanelLayoutNode>,
    ) -> Result<bool> {
        if self.config.ui_state.panel_layout == panel_layout {
            return Ok(false);
        }

        self.config.ui_state.panel_layout = panel_layout;
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        Ok(true)
    }

    /// # Errors
    ///
    /// This function will return an error if `indication` is not a valid Windows
    /// path segment, or if config/event persistence fails.
    pub fn add_indication_preset(&mut self, indication: &str) -> Result<()> {
        validate_indication(indication)?;
        if contains_indication(&self.config.indication_presets, indication) {
            return Ok(());
        }
        self.config.indication_presets.push(indication.to_string());
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        self.append_event(&ProjectEvent::IndicationPresetAdded {
            occurred_at: now_timestamp(),
            indication: indication.to_string(),
        })
    }

    /// # Errors
    ///
    /// This function will return an error if the new preset name is invalid or if
    /// config/event persistence fails.
    pub fn rename_indication_preset(
        &mut self,
        old_indication: &str,
        new_indication: &str,
    ) -> Result<()> {
        validate_indication(new_indication)?;
        let old_normalized = normalize_indication(old_indication);
        let new_normalized = normalize_indication(new_indication);
        if old_normalized == new_normalized {
            if let Some(existing) = self
                .config
                .indication_presets
                .iter_mut()
                .find(|existing| normalize_indication(existing) == old_normalized)
                && existing != new_indication
            {
                *existing = new_indication.to_string();
                write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
            }
            return Ok(());
        }
        ensure!(
            !contains_indication(&self.config.indication_presets, new_indication),
            "Duplicate indication: {new_indication}"
        );

        let Some(existing) = self
            .config
            .indication_presets
            .iter_mut()
            .find(|existing| normalize_indication(existing) == old_normalized)
        else {
            return Ok(());
        };
        *existing = new_indication.to_string();
        for configured in &mut self.config.decompress_indications {
            if normalize_indication(configured) == old_normalized {
                *configured = new_indication.to_string();
            }
        }
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        self.append_event(&ProjectEvent::IndicationPresetRenamed {
            occurred_at: now_timestamp(),
            old_indication: old_indication.to_string(),
            new_indication: new_indication.to_string(),
        })
    }

    /// # Errors
    ///
    /// This function will return an error if persistence fails.
    pub fn add_decompress_indication(&mut self, indication: &str) -> Result<()> {
        validate_indication(indication)?;
        if contains_indication(&self.config.decompress_indications, indication) {
            return Ok(());
        }
        self.config
            .decompress_indications
            .push(indication.to_string());
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        self.append_event(&ProjectEvent::DecompressIndicationAdded {
            occurred_at: now_timestamp(),
            indication: indication.to_string(),
        })
    }

    /// # Errors
    ///
    /// This function will return an error if persistence fails.
    pub fn remove_decompress_indication(&mut self, indication: &str) -> Result<()> {
        validate_indication(indication)?;
        let original_len = self.config.decompress_indications.len();
        self.config
            .decompress_indications
            .retain(|existing| normalize_indication(existing) != normalize_indication(indication));
        if self.config.decompress_indications.len() == original_len {
            return Ok(());
        }
        write_project_config(&self.home.join(PROJECT_CONFIG_FILE), &self.config)?;
        self.append_event(&ProjectEvent::DecompressIndicationRemoved {
            occurred_at: now_timestamp(),
            indication: indication.to_string(),
        })
    }

    /// # Errors
    ///
    /// This function will return an error if persistence fails.
    pub fn set_decompress_indication_enabled(
        &mut self,
        indication: &str,
        enabled: bool,
    ) -> Result<()> {
        if enabled {
            self.add_decompress_indication(indication)
        } else {
            self.remove_decompress_indication(indication)
        }
    }

    /// # Errors
    ///
    /// This function will return an error if event persistence fails.
    pub fn change_indication(
        &mut self,
        virtual_path: &VirtualPath,
        indication: &str,
        polarity: IndicationPolarity,
        source_bkpi_path: &Path,
    ) -> Result<()> {
        validate_indication(indication)?;
        let source_bkpi_path = canonicalize_existing_file(source_bkpi_path)?;
        self.append_event(&ProjectEvent::IndicationChanged {
            occurred_at: now_timestamp(),
            virtual_path: virtual_path.render(),
            indication: indication.to_string(),
            polarity,
            source_bkpi_path,
        })
    }

    /// # Errors
    ///
    /// This function will return an error if event persistence fails.
    pub fn clear_indication(
        &mut self,
        virtual_path: &VirtualPath,
        indication: &str,
        source_bkpi_path: &Path,
    ) -> Result<()> {
        validate_indication(indication)?;
        let source_bkpi_path = canonicalize_existing_file(source_bkpi_path)?;
        self.append_event(&ProjectEvent::IndicationCleared {
            occurred_at: now_timestamp(),
            virtual_path: virtual_path.render(),
            indication: indication.to_string(),
            source_bkpi_path,
        })
    }

    #[must_use]
    pub fn expected_output_path(&self, indication: &str, virtual_path: &VirtualPath) -> PathBuf {
        let mut path = self.home.join(INDICATED_DIR).join(indication);
        for component in virtual_path_components(virtual_path) {
            path.push(escape_virtual_path_component(&component));
        }
        path
    }

    #[must_use]
    pub fn missing_decompression_requests(
        &self,
        queued_or_running_outputs: &BTreeSet<PathBuf>,
    ) -> Vec<EnsureDecompressedRequest> {
        let decompress = self
            .config
            .decompress_indications
            .iter()
            .map(|indication| normalize_indication(indication))
            .collect::<BTreeSet<_>>();
        let mut requests = Vec::new();
        for (virtual_path, indications) in self.projection.latest_indications() {
            for projected in indications.values() {
                if projected.polarity != IndicationPolarity::Applied {
                    continue;
                }
                if !decompress.contains(&normalize_indication(&projected.display_indication)) {
                    continue;
                }
                let Ok(path) = VirtualPath::default().resolve(virtual_path) else {
                    continue;
                };
                let output_path = self.expected_output_path(&projected.display_indication, &path);
                if output_path.exists() || queued_or_running_outputs.contains(&output_path) {
                    continue;
                }
                requests.push(EnsureDecompressedRequest {
                    virtual_path: path,
                    indication: projected.display_indication.clone(),
                    output_path,
                });
            }
        }
        requests
    }
}

impl EventProjection {
    #[must_use]
    pub fn latest_indications(&self) -> &BTreeMap<String, BTreeMap<String, ProjectedIndication>> {
        &self.latest_indications
    }

    #[must_use]
    pub fn indications_for_path(
        &self,
        virtual_path: &VirtualPath,
    ) -> Option<&BTreeMap<String, ProjectedIndication>> {
        self.latest_indications.get(&virtual_path.render())
    }

    #[must_use]
    pub fn events_for_path(&self, virtual_path: &VirtualPath) -> &[ProjectEvent] {
        self.events_by_virtual_path
            .get(&virtual_path.render())
            .map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn tree_view_state(&self, view_id: &str) -> Option<&ProjectedTreeViewState> {
        self.tree_views.get(view_id)
    }

    #[must_use]
    pub fn latest_tree_selection(&self) -> Option<&ProjectedTreeSelectionState> {
        self.latest_tree_selection.as_ref()
    }

    fn apply(&mut self, event: &ProjectEvent) {
        if let ProjectEvent::IndicationChanged {
            occurred_at,
            virtual_path,
            indication,
            polarity,
            source_bkpi_path,
        } = event
        {
            self.latest_indications
                .entry(virtual_path.clone())
                .or_default()
                .insert(
                    normalize_indication(indication),
                    ProjectedIndication {
                        display_indication: indication.clone(),
                        polarity: *polarity,
                        occurred_at: occurred_at.clone(),
                        source_bkpi_path: source_bkpi_path.clone(),
                    },
                );
        }

        if let ProjectEvent::IndicationCleared {
            virtual_path,
            indication,
            ..
        } = event
            && let Some(indications) = self.latest_indications.get_mut(virtual_path)
        {
            indications.remove(&normalize_indication(indication));
            if indications.is_empty() {
                self.latest_indications.remove(virtual_path);
            }
        }

        if let Some(virtual_path) = event.virtual_path() {
            self.events_by_virtual_path
                .entry(virtual_path.to_string())
                .or_default()
                .push(event.clone());
        }

        match event {
            ProjectEvent::TreeViewExpanded {
                view_id,
                virtual_path,
                ..
            } => {
                if virtual_path != "/" {
                    self.tree_views
                        .entry(view_id.clone())
                        .or_default()
                        .expanded_paths
                        .insert(virtual_path.clone());
                }
            }
            ProjectEvent::TreeViewCollapsed {
                view_id,
                virtual_path,
                ..
            } => {
                if let Some(state) = self.tree_views.get_mut(view_id) {
                    state.expanded_paths.remove(virtual_path);
                    if state.expanded_paths.is_empty() {
                        self.tree_views.remove(view_id);
                    }
                }
            }
            ProjectEvent::TreeSelectionChanged {
                view_id,
                selected_virtual_paths,
                ..
            } => {
                self.latest_tree_selection = Some(ProjectedTreeSelectionState {
                    view_id: view_id.clone(),
                    selected_paths: dedup_virtual_path_strings(selected_virtual_paths.clone()),
                });
            }
            ProjectEvent::ProjectCreated { .. }
            | ProjectEvent::BackupOpened { .. }
            | ProjectEvent::IndicationPresetAdded { .. }
            | ProjectEvent::IndicationPresetRemoved { .. }
            | ProjectEvent::IndicationPresetRenamed { .. }
            | ProjectEvent::DecompressIndicationAdded { .. }
            | ProjectEvent::DecompressIndicationRemoved { .. }
            | ProjectEvent::IndicationChanged { .. }
            | ProjectEvent::IndicationCleared { .. }
            | ProjectEvent::EnsureDecompressed { .. }
            | ProjectEvent::EnsureDecompressedFailed { .. } => {}
        }
    }
}

impl ProjectedTreeViewState {
    #[must_use]
    pub fn expanded_paths(&self) -> &BTreeSet<String> {
        &self.expanded_paths
    }

    #[must_use]
    pub fn is_expanded(&self, path: &str) -> bool {
        self.expanded_paths.contains(path)
    }
}

impl ProjectedTreeSelectionState {
    #[must_use]
    pub fn view_id(&self) -> &str {
        &self.view_id
    }

    #[must_use]
    pub fn selected_paths(&self) -> &[String] {
        &self.selected_paths
    }
}

impl ProjectEvent {
    #[must_use]
    pub fn virtual_path(&self) -> Option<&str> {
        match self {
            Self::IndicationChanged { virtual_path, .. }
            | Self::IndicationCleared { virtual_path, .. }
            | Self::EnsureDecompressed { virtual_path, .. }
            | Self::EnsureDecompressedFailed { virtual_path, .. } => Some(virtual_path),
            Self::ProjectCreated { .. }
            | Self::BackupOpened { .. }
            | Self::IndicationPresetAdded { .. }
            | Self::IndicationPresetRemoved { .. }
            | Self::IndicationPresetRenamed { .. }
            | Self::DecompressIndicationAdded { .. }
            | Self::DecompressIndicationRemoved { .. }
            | Self::TreeViewExpanded { .. }
            | Self::TreeViewCollapsed { .. }
            | Self::TreeSelectionChanged { .. } => None,
        }
    }
}

impl EventLog {
    /// # Errors
    ///
    /// This function will return an error if the log cannot be opened.
    pub fn open(path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .wrap_err_with(|| format!("Failed to open event log {}", path.display()))?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
        })
    }

    /// # Errors
    ///
    /// This function will return an error if the event cannot be serialized,
    /// written, or flushed.
    pub fn write_and_flush(&mut self, event: &ProjectEvent) -> Result<()> {
        self.write_one(event)?;
        self.flush()
    }

    /// # Errors
    ///
    /// This function will return an error if a scoped write or flush fails.
    pub fn write_scope(
        &mut self,
        write_events: impl FnOnce(&mut EventWriteScope<'_>) -> Result<()>,
    ) -> Result<Vec<ProjectEvent>> {
        let mut scope = EventWriteScope {
            event_log: self,
            pending: Vec::new(),
        };
        write_events(&mut scope)?;
        scope.event_log.flush()?;
        Ok(scope.pending)
    }

    fn write_one(&mut self, event: &ProjectEvent) -> Result<()> {
        let persisted = PersistedProjectEvent::from(event);
        facet_json::to_writer_std(&mut self.writer, &persisted)
            .wrap_err_with(|| format!("Failed to serialize event for {}", self.path.display()))?;
        self.writer
            .write_all(b"\n")
            .wrap_err_with(|| format!("Failed to write event newline to {}", self.path.display()))
    }

    fn flush(&mut self) -> Result<()> {
        self.writer
            .flush()
            .wrap_err_with(|| format!("Failed to flush event log {}", self.path.display()))
    }
}

impl EventWriteScope<'_> {
    /// # Errors
    ///
    /// This function will return an error if the event cannot be appended.
    pub fn write(&mut self, event: ProjectEvent) -> Result<()> {
        self.event_log.write_one(&event)?;
        self.pending.push(event);
        Ok(())
    }
}

/// # Errors
///
/// This function will return an error if recents cannot be read.
pub fn read_recent_projects(app_home: &AppHome) -> Result<RecentProjectsFile> {
    let path = app_home.file_path(RECENT_PROJECTS_FILE);
    if !path.exists() {
        return Ok(RecentProjectsFile::default());
    }
    let text = std::fs::read_to_string(&path)
        .wrap_err_with(|| format!("Failed to read {}", path.display()))?;
    let persisted: PersistedRecentProjectsFile = facet_json::from_str(&text)
        .wrap_err_with(|| format!("Failed to parse {}", path.display()))?;
    Ok(RecentProjectsFile::from(persisted))
}

/// # Errors
///
/// This function will return an error if the recents file cannot be written.
pub fn record_recent_project(app_home: &AppHome, project_path: &Path) -> Result<()> {
    app_home.ensure_dir()?;
    let canonical = canonicalize_existing_dir(project_path)?;
    let mut recents = read_recent_projects(app_home).unwrap_or_default();
    recents
        .recent_projects
        .retain(|entry| entry.path != canonical);
    recents.recent_projects.push(RecentProjectEntry {
        path: canonical,
        last_opened_at: now_timestamp(),
    });
    recents
        .recent_projects
        .sort_by(|left, right| right.last_opened_at.cmp(&left.last_opened_at));
    recents
        .recent_projects
        .truncate(DEFAULT_MAX_RECENT_PROJECTS);
    let path = app_home.file_path(RECENT_PROJECTS_FILE);
    let text = facet_json::to_string_pretty(&PersistedRecentProjectsFile::from(&recents))?;
    std::fs::write(&path, text).wrap_err_with(|| format!("Failed to write {}", path.display()))
}

/// # Errors
///
/// This function will return an error if the path is not an existing file.
pub fn canonicalize_existing_file(path: &Path) -> Result<PathBuf> {
    let canonical = dunce::canonicalize(path)
        .wrap_err_with(|| format!("Failed to canonicalize file {}", path.display()))?;
    ensure!(canonical.is_file(), "{} is not a file", canonical.display());
    Ok(canonical)
}

/// # Errors
///
/// This function will return an error if the path is not an existing directory.
pub fn canonicalize_existing_dir(path: &Path) -> Result<PathBuf> {
    let canonical = dunce::canonicalize(path)
        .wrap_err_with(|| format!("Failed to canonicalize directory {}", path.display()))?;
    ensure!(
        canonical.is_dir(),
        "{} is not a directory",
        canonical.display()
    );
    Ok(canonical)
}

/// # Errors
///
/// This function will return an error if the indication is not a valid Windows
/// path segment for project output folders.
pub fn validate_indication(indication: &str) -> Result<()> {
    ensure!(!indication.trim().is_empty(), "Indication cannot be empty");
    ensure!(
        indication == indication.trim(),
        "Indication cannot start or end with whitespace"
    );
    ensure!(
        !indication.ends_with('.'),
        "Indication cannot end with a dot"
    );
    ensure!(indication.len() <= 120, "Indication is too long");
    for ch in indication.chars() {
        ensure!(
            !matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !ch.is_control(),
            "Indication contains a character that is not valid in a Windows path segment: {ch:?}"
        );
    }
    let upper = indication.to_ascii_uppercase();
    ensure!(
        !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !(upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.as_bytes()[3].is_ascii_digit()
                && upper.as_bytes()[3] != b'0'),
        "Indication cannot be a reserved Windows device name"
    );
    Ok(())
}

#[must_use]
pub fn normalize_indication(indication: &str) -> String {
    indication.to_lowercase()
}

#[must_use]
pub fn escape_virtual_path_component(component: &str) -> String {
    let mut escaped = String::new();
    for byte in component.as_bytes() {
        let ch = char::from(*byte);
        if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '-' | '_' | '(' | ')' | '&') {
            escaped.push(ch);
        } else {
            escaped.push('%');
            let _ = write!(escaped, "{byte:02X}");
        }
    }
    while escaped.ends_with(' ') || escaped.ends_with('.') {
        let Some(byte) = escaped.pop().map(|ch| ch as u8) else {
            break;
        };
        let _ = write!(escaped, "%{byte:02X}");
    }
    if escaped.is_empty() {
        return "%00".to_string();
    }
    let upper = escaped.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
    {
        format!("%{escaped}")
    } else {
        escaped
    }
}

/// # Errors
///
/// This function will return an error if the source cannot be read from the
/// backup or if the destination cannot be written.
pub fn ensure_decompressed_output(
    archive: &crate::hyper::BackupArchive,
    request: &EnsureDecompressedRequest,
) -> Result<EnsureDecompressedOutcome> {
    ensure_decompressed_output_cancellable(archive, request, || false)
}

/// # Errors
///
/// This function will return an error if the source cannot be read from the
/// backup, the destination cannot be written, or the operation is cancelled.
pub fn ensure_decompressed_output_cancellable(
    archive: &crate::hyper::BackupArchive,
    request: &EnsureDecompressedRequest,
    should_cancel: impl FnMut() -> bool,
) -> Result<EnsureDecompressedOutcome> {
    if request.output_path.exists() {
        return Ok(EnsureDecompressedOutcome {
            virtual_path: request.virtual_path.clone(),
            indication: request.indication.clone(),
            output_path: request.output_path.clone(),
            bytes_copied: 0,
        });
    }
    if let Some(parent) = request.output_path.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("Failed to create {}", parent.display()))?;
    }
    let bytes =
        archive.read_virtual_file_bytes_cancellable(&request.virtual_path, should_cancel)?;
    std::fs::write(&request.output_path, &bytes)
        .wrap_err_with(|| format!("Failed to write {}", request.output_path.display()))?;
    Ok(EnsureDecompressedOutcome {
        virtual_path: request.virtual_path.clone(),
        indication: request.indication.clone(),
        output_path: request.output_path.clone(),
        bytes_copied: u64::try_from(bytes.len())?,
    })
}

fn validate_indication_list(indications: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for indication in indications {
        validate_indication(indication)?;
        let normalized = normalize_indication(indication);
        ensure!(
            seen.insert(normalized),
            "Duplicate indication: {indication}"
        );
    }
    Ok(())
}

fn contains_indication(indications: &[String], indication: &str) -> bool {
    let needle = normalize_indication(indication);
    indications
        .iter()
        .any(|existing| normalize_indication(existing) == needle)
}

fn upsert_recent_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    paths.retain(|existing| existing != &path);
    paths.insert(0, path);
    paths.truncate(DEFAULT_MAX_RECENT_PROJECTS);
}

fn create_project_dirs(home: &Path) -> Result<()> {
    let directory = INDICATED_DIR;
    std::fs::create_dir_all(home.join(directory))
        .wrap_err_with(|| format!("Failed to create project directory {directory}"))?;
    Ok(())
}

fn ensure_directory_is_empty_or_projectless(home: &Path) -> Result<()> {
    let mut entries = std::fs::read_dir(home)
        .wrap_err_with(|| format!("Failed to enumerate {}", home.display()))?;
    if entries.next().is_some() {
        bail!("Project directory {} is not empty", home.display());
    }
    Ok(())
}

fn write_project_config(path: &Path, config: &AnnicurationProjectConfig) -> Result<()> {
    validate_indication_list(&config.indication_presets)?;
    validate_indication_list(&config.decompress_indications)?;
    let text = facet_json::to_string_pretty(&PersistedAnnicurationProjectConfig::from(config))?;
    std::fs::write(path, text).wrap_err_with(|| format!("Failed to write {}", path.display()))
}

fn read_project_config(path: &Path) -> Result<AnnicurationProjectConfig> {
    let text = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("Failed to read project config {}", path.display()))?;
    let persisted: PersistedAnnicurationProjectConfig = facet_json::from_str(&text)
        .wrap_err_with(|| format!("Failed to parse project config {}", path.display()))?;
    Ok(AnnicurationProjectConfig::from(persisted))
}

fn replay_config_events(config: &mut AnnicurationProjectConfig, events: &[ProjectEvent]) {
    for event in events {
        match event {
            ProjectEvent::IndicationPresetAdded { indication, .. } => {
                if !contains_indication(&config.indication_presets, indication) {
                    config.indication_presets.push(indication.clone());
                }
            }
            ProjectEvent::IndicationPresetRemoved { indication, .. } => {
                config.indication_presets.retain(|existing| {
                    normalize_indication(existing) != normalize_indication(indication)
                });
            }
            ProjectEvent::IndicationPresetRenamed {
                old_indication,
                new_indication,
                ..
            } => {
                if let Some(existing) = config.indication_presets.iter_mut().find(|existing| {
                    normalize_indication(existing) == normalize_indication(old_indication)
                }) {
                    existing.clone_from(new_indication);
                }
                for configured in &mut config.decompress_indications {
                    if normalize_indication(configured) == normalize_indication(old_indication) {
                        configured.clone_from(new_indication);
                    }
                }
            }
            ProjectEvent::DecompressIndicationAdded { indication, .. } => {
                if !contains_indication(&config.decompress_indications, indication) {
                    config.decompress_indications.push(indication.clone());
                }
            }
            ProjectEvent::DecompressIndicationRemoved { indication, .. } => {
                config.decompress_indications.retain(|existing| {
                    normalize_indication(existing) != normalize_indication(indication)
                });
            }
            ProjectEvent::ProjectCreated { .. }
            | ProjectEvent::BackupOpened { .. }
            | ProjectEvent::IndicationChanged { .. }
            | ProjectEvent::IndicationCleared { .. }
            | ProjectEvent::EnsureDecompressed { .. }
            | ProjectEvent::EnsureDecompressedFailed { .. }
            | ProjectEvent::TreeViewExpanded { .. }
            | ProjectEvent::TreeViewCollapsed { .. }
            | ProjectEvent::TreeSelectionChanged { .. } => {}
        }
    }
}

fn validate_tree_view_id(view_id: &str) -> Result<()> {
    ensure!(!view_id.trim().is_empty(), "Tree view id cannot be empty");
    ensure!(view_id == view_id.trim(), "Tree view id cannot be padded");
    Ok(())
}

fn dedup_virtual_path_strings(paths: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::new();
    for path in paths {
        if path == "/" {
            continue;
        }
        if seen.insert(path.clone()) {
            deduped.push(path);
        }
    }
    deduped
}

fn read_events(path: &Path) -> Result<Vec<ProjectEvent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(path).wrap_err_with(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line.wrap_err_with(|| {
            format!("Failed to read line {} from {}", index + 1, path.display())
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let event: PersistedProjectEvent = facet_json::from_str(&line)
            .wrap_err_with(|| format!("Malformed event at {}:{}", path.display(), index + 1))?;
        events.push(ProjectEvent::from(event));
    }
    Ok(events)
}

impl From<&AnnicurationProjectConfig> for PersistedAnnicurationProjectConfig {
    fn from(config: &AnnicurationProjectConfig) -> Self {
        Self {
            schema_version: config.schema_version,
            name: config.name.clone(),
            created_at: config.created_at.clone(),
            last_active_backup: config.last_active_backup.as_deref().map(path_to_string),
            recent_backups: config
                .recent_backups
                .iter()
                .map(PathBuf::as_path)
                .map(path_to_string)
                .collect(),
            indication_presets: config.indication_presets.clone(),
            decompress_indications: config.decompress_indications.clone(),
            preview_cache_limit_bytes: config.preview_cache_limit_bytes,
            preview_concurrent_loading_limit: config.preview_concurrent_loading_limit,
            decompression_concurrency_limit: config.decompression_concurrency_limit,
            ui_state: config.ui_state.clone(),
        }
    }
}

impl From<PersistedAnnicurationProjectConfig> for AnnicurationProjectConfig {
    fn from(config: PersistedAnnicurationProjectConfig) -> Self {
        Self {
            schema_version: config.schema_version,
            name: config.name,
            created_at: config.created_at,
            last_active_backup: config.last_active_backup.map(PathBuf::from),
            recent_backups: config
                .recent_backups
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            indication_presets: config.indication_presets,
            decompress_indications: config.decompress_indications,
            preview_cache_limit_bytes: config.preview_cache_limit_bytes,
            preview_concurrent_loading_limit: config.preview_concurrent_loading_limit,
            decompression_concurrency_limit: config.decompression_concurrency_limit,
            ui_state: config.ui_state,
        }
    }
}

impl From<&RecentProjectsFile> for PersistedRecentProjectsFile {
    fn from(recents: &RecentProjectsFile) -> Self {
        Self {
            recent_projects: recents
                .recent_projects
                .iter()
                .map(PersistedRecentProjectEntry::from)
                .collect(),
        }
    }
}

impl From<PersistedRecentProjectsFile> for RecentProjectsFile {
    fn from(recents: PersistedRecentProjectsFile) -> Self {
        Self {
            recent_projects: recents
                .recent_projects
                .into_iter()
                .map(RecentProjectEntry::from)
                .collect(),
        }
    }
}

impl From<&RecentProjectEntry> for PersistedRecentProjectEntry {
    fn from(entry: &RecentProjectEntry) -> Self {
        Self {
            path: path_to_string(&entry.path),
            last_opened_at: entry.last_opened_at.clone(),
        }
    }
}

impl From<PersistedRecentProjectEntry> for RecentProjectEntry {
    fn from(entry: PersistedRecentProjectEntry) -> Self {
        Self {
            path: PathBuf::from(entry.path),
            last_opened_at: entry.last_opened_at,
        }
    }
}

impl From<&ProjectEvent> for PersistedProjectEvent {
    #[expect(
        clippy::too_many_lines,
        reason = "the persisted event mapping is an exhaustive variant-by-variant conversion"
    )]
    fn from(event: &ProjectEvent) -> Self {
        match event {
            ProjectEvent::ProjectCreated {
                occurred_at,
                schema_version,
                project_name,
            } => Self::ProjectCreated {
                occurred_at: occurred_at.clone(),
                schema_version: *schema_version,
                project_name: project_name.clone(),
            },
            ProjectEvent::BackupOpened {
                occurred_at,
                source_bkpi_path,
            } => Self::BackupOpened {
                occurred_at: occurred_at.clone(),
                source_bkpi_path: path_to_string(source_bkpi_path),
            },
            ProjectEvent::IndicationPresetAdded {
                occurred_at,
                indication,
            } => Self::IndicationPresetAdded {
                occurred_at: occurred_at.clone(),
                indication: indication.clone(),
            },
            ProjectEvent::IndicationPresetRemoved {
                occurred_at,
                indication,
            } => Self::IndicationPresetRemoved {
                occurred_at: occurred_at.clone(),
                indication: indication.clone(),
            },
            ProjectEvent::IndicationPresetRenamed {
                occurred_at,
                old_indication,
                new_indication,
            } => Self::IndicationPresetRenamed {
                occurred_at: occurred_at.clone(),
                old_indication: old_indication.clone(),
                new_indication: new_indication.clone(),
            },
            ProjectEvent::DecompressIndicationAdded {
                occurred_at,
                indication,
            } => Self::DecompressIndicationAdded {
                occurred_at: occurred_at.clone(),
                indication: indication.clone(),
            },
            ProjectEvent::DecompressIndicationRemoved {
                occurred_at,
                indication,
            } => Self::DecompressIndicationRemoved {
                occurred_at: occurred_at.clone(),
                indication: indication.clone(),
            },
            ProjectEvent::IndicationChanged {
                occurred_at,
                virtual_path,
                indication,
                polarity,
                source_bkpi_path,
            } => Self::IndicationChanged {
                occurred_at: occurred_at.clone(),
                virtual_path: virtual_path.clone(),
                indication: indication.clone(),
                polarity: *polarity,
                source_bkpi_path: path_to_string(source_bkpi_path),
            },
            ProjectEvent::IndicationCleared {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
            } => Self::IndicationCleared {
                occurred_at: occurred_at.clone(),
                virtual_path: virtual_path.clone(),
                indication: indication.clone(),
                source_bkpi_path: path_to_string(source_bkpi_path),
            },
            ProjectEvent::EnsureDecompressed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
                output_path,
                bytes_copied,
            } => Self::EnsureDecompressed {
                occurred_at: occurred_at.clone(),
                virtual_path: virtual_path.clone(),
                indication: indication.clone(),
                source_bkpi_path: path_to_string(source_bkpi_path),
                output_path: path_to_string(output_path),
                bytes_copied: *bytes_copied,
            },
            ProjectEvent::EnsureDecompressedFailed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
                output_path,
                error,
            } => Self::EnsureDecompressedFailed {
                occurred_at: occurred_at.clone(),
                virtual_path: virtual_path.clone(),
                indication: indication.clone(),
                source_bkpi_path: path_to_string(source_bkpi_path),
                output_path: path_to_string(output_path),
                error: error.clone(),
            },
            ProjectEvent::TreeViewExpanded {
                occurred_at,
                view_id,
                virtual_path,
            } => Self::TreeViewExpanded {
                occurred_at: occurred_at.clone(),
                view_id: view_id.clone(),
                virtual_path: virtual_path.clone(),
            },
            ProjectEvent::TreeViewCollapsed {
                occurred_at,
                view_id,
                virtual_path,
            } => Self::TreeViewCollapsed {
                occurred_at: occurred_at.clone(),
                view_id: view_id.clone(),
                virtual_path: virtual_path.clone(),
            },
            ProjectEvent::TreeSelectionChanged {
                occurred_at,
                view_id,
                selected_virtual_paths,
            } => Self::TreeSelectionChanged {
                occurred_at: occurred_at.clone(),
                view_id: view_id.clone(),
                selected_virtual_paths: selected_virtual_paths.clone(),
            },
        }
    }
}

impl From<PersistedProjectEvent> for ProjectEvent {
    #[expect(
        clippy::too_many_lines,
        reason = "the runtime event mapping is an exhaustive variant-by-variant conversion"
    )]
    fn from(event: PersistedProjectEvent) -> Self {
        match event {
            PersistedProjectEvent::ProjectCreated {
                occurred_at,
                schema_version,
                project_name,
            } => Self::ProjectCreated {
                occurred_at,
                schema_version,
                project_name,
            },
            PersistedProjectEvent::BackupOpened {
                occurred_at,
                source_bkpi_path,
            } => Self::BackupOpened {
                occurred_at,
                source_bkpi_path: PathBuf::from(source_bkpi_path),
            },
            PersistedProjectEvent::IndicationPresetAdded {
                occurred_at,
                indication,
            } => Self::IndicationPresetAdded {
                occurred_at,
                indication,
            },
            PersistedProjectEvent::IndicationPresetRemoved {
                occurred_at,
                indication,
            } => Self::IndicationPresetRemoved {
                occurred_at,
                indication,
            },
            PersistedProjectEvent::IndicationPresetRenamed {
                occurred_at,
                old_indication,
                new_indication,
            } => Self::IndicationPresetRenamed {
                occurred_at,
                old_indication,
                new_indication,
            },
            PersistedProjectEvent::DecompressIndicationAdded {
                occurred_at,
                indication,
            } => Self::DecompressIndicationAdded {
                occurred_at,
                indication,
            },
            PersistedProjectEvent::DecompressIndicationRemoved {
                occurred_at,
                indication,
            } => Self::DecompressIndicationRemoved {
                occurred_at,
                indication,
            },
            PersistedProjectEvent::IndicationChanged {
                occurred_at,
                virtual_path,
                indication,
                polarity,
                source_bkpi_path,
            } => Self::IndicationChanged {
                occurred_at,
                virtual_path,
                indication,
                polarity,
                source_bkpi_path: PathBuf::from(source_bkpi_path),
            },
            PersistedProjectEvent::IndicationCleared {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
            } => Self::IndicationCleared {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path: PathBuf::from(source_bkpi_path),
            },
            PersistedProjectEvent::EnsureDecompressed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
                output_path,
                bytes_copied,
            } => Self::EnsureDecompressed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path: PathBuf::from(source_bkpi_path),
                output_path: PathBuf::from(output_path),
                bytes_copied,
            },
            PersistedProjectEvent::EnsureDecompressedFailed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path,
                output_path,
                error,
            } => Self::EnsureDecompressedFailed {
                occurred_at,
                virtual_path,
                indication,
                source_bkpi_path: PathBuf::from(source_bkpi_path),
                output_path: PathBuf::from(output_path),
                error,
            },
            PersistedProjectEvent::TreeViewExpanded {
                occurred_at,
                view_id,
                virtual_path,
            } => Self::TreeViewExpanded {
                occurred_at,
                view_id,
                virtual_path,
            },
            PersistedProjectEvent::TreeViewCollapsed {
                occurred_at,
                view_id,
                virtual_path,
            } => Self::TreeViewCollapsed {
                occurred_at,
                view_id,
                virtual_path,
            },
            PersistedProjectEvent::TreeSelectionChanged {
                occurred_at,
                view_id,
                selected_virtual_paths,
            } => Self::TreeSelectionChanged {
                occurred_at,
                view_id,
                selected_virtual_paths,
            },
        }
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn virtual_path_components(path: &VirtualPath) -> Vec<String> {
    path.render()
        .trim_start_matches('/')
        .split('/')
        .filter(|component| !component.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn now_timestamp() -> String {
    Utc::now().to_rfc3339()
}

#[derive(Debug, Default)]
pub struct DecompressionQueueProjection {
    pending: VecDeque<EnsureDecompressedRequest>,
    queued_outputs: BTreeSet<PathBuf>,
}

impl DecompressionQueueProjection {
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn queued_outputs(&self) -> &BTreeSet<PathBuf> {
        &self.queued_outputs
    }

    #[must_use]
    pub fn pending_requests(&self) -> Vec<EnsureDecompressedRequest> {
        self.pending.iter().cloned().collect()
    }

    pub fn enqueue_missing(
        &mut self,
        requests: impl IntoIterator<Item = EnsureDecompressedRequest>,
    ) -> usize {
        let mut added = 0;
        for request in requests {
            if self.queued_outputs.insert(request.output_path.clone()) {
                self.pending.push_back(request);
                added += 1;
            }
        }
        added
    }

    pub fn replace_pending(
        &mut self,
        requests: impl IntoIterator<Item = EnsureDecompressedRequest>,
    ) -> usize {
        self.pending.clear();
        self.queued_outputs.clear();
        self.enqueue_missing(requests)
    }

    pub fn dequeue_output(&mut self, output_path: &Path) -> Option<EnsureDecompressedRequest> {
        let index = self
            .pending
            .iter()
            .position(|request| request.output_path == output_path)?;
        let request = self.pending.remove(index)?;
        self.queued_outputs.remove(&request.output_path);
        Some(request)
    }

    pub fn pop_front(&mut self) -> Option<EnsureDecompressedRequest> {
        let request = self.pending.pop_front()?;
        self.queued_outputs.remove(&request.output_path);
        Some(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn indication_validation_rejects_windows_invalid_names() {
        assert!(validate_indication("Mom&Dad").is_ok());
        assert!(validate_indication("scrapbook cover").is_ok());
        assert!(validate_indication("print: 5x7").is_err());
        assert!(validate_indication("CON").is_err());
        assert!(validate_indication("trailing ").is_err());
    }

    #[test]
    fn event_log_bails_on_malformed_lines() {
        let dir = tempdir().expect("tempdir should work");
        let events_path = dir.path().join(PROJECT_EVENTS_FILE);
        std::fs::write(&events_path, "{ nope\n").expect("write should work");

        let result = read_events(&events_path);

        assert!(result.is_err());
    }

    #[test]
    fn project_create_writes_defaults_and_project_created_event() {
        let dir = tempdir().expect("tempdir should work");
        let project = AnnicurationProject::create(dir.path()).expect("project create should work");

        assert_eq!(
            project.config().indication_presets,
            ["keep", "skip", "maybe"]
        );
        assert_eq!(project.config().decompress_indications, ["keep"]);
        assert!(project.home().join(INDICATED_DIR).is_dir());
        assert!(project.home().join(PROJECT_EVENTS_FILE).is_file());
    }

    #[test]
    fn reopening_project_rehydrates_decompression_requests_from_events() {
        let dir = tempdir().expect("tempdir should work");
        let backup_path = dir.path().join("source.bkpi");
        let project_path = dir.path().join("project");
        std::fs::create_dir(&project_path).expect("project dir should create");
        std::fs::write(&backup_path, "bkpi").expect("backup placeholder should write");

        let mut project =
            AnnicurationProject::create(&project_path).expect("project create should work");
        let virtual_path = VirtualPath::default()
            .resolve("/photo.jpg")
            .expect("path should parse");

        project
            .change_indication(
                &virtual_path,
                "keep",
                IndicationPolarity::Applied,
                &backup_path,
            )
            .expect("indication write should work");
        assert_eq!(
            project
                .missing_decompression_requests(&BTreeSet::new())
                .len(),
            1
        );

        project
            .remove_decompress_indication("keep")
            .expect("remove should work");
        let reopened = AnnicurationProject::open(&project_path).expect("reopen should work");
        assert!(reopened.config().decompress_indications.is_empty());
        assert!(
            reopened
                .missing_decompression_requests(&BTreeSet::new())
                .is_empty()
        );

        let mut reopened = reopened;
        reopened
            .add_decompress_indication("keep")
            .expect("re-add should work");
        let reopened_again =
            AnnicurationProject::open(&project_path).expect("second reopen should work");
        assert_eq!(reopened_again.config().decompress_indications, ["keep"]);
        assert_eq!(
            reopened_again
                .missing_decompression_requests(&BTreeSet::new())
                .len(),
            1
        );
    }

    #[test]
    fn reopening_project_replays_backup_tree_ui_state_events() {
        let dir = tempdir().expect("tempdir should work");
        let project_path = dir.path().join("project");
        std::fs::create_dir(&project_path).expect("project dir should create");

        let mut project =
            AnnicurationProject::create(&project_path).expect("project create should work");
        let photos = VirtualPath::default()
            .resolve("/photos")
            .expect("photos should resolve");
        let trip = photos.resolve("trip").expect("trip should resolve");
        let selected = trip.resolve("pic.jpg").expect("pic should resolve");

        assert!(
            project
                .record_tree_view_expanded(BACKUP_TREE_VIEW_ID, &photos)
                .expect("expand event should persist")
        );
        assert!(
            project
                .record_tree_view_expanded(BACKUP_TREE_VIEW_ID, &trip)
                .expect("expand event should persist")
        );
        assert!(
            project
                .record_tree_selection(INDICATED_ITEMS_VIEW_ID, &[selected])
                .expect("selection event should persist")
        );
        assert!(
            project
                .set_backup_tree_scroll_offset_px(144)
                .expect("scroll offset write should work")
        );

        let reopened = AnnicurationProject::open(&project_path).expect("reopen should work");
        let tree_state = reopened
            .projection()
            .tree_view_state(BACKUP_TREE_VIEW_ID)
            .expect("backup tree state should replay");
        let selection_state = reopened
            .projection()
            .latest_tree_selection()
            .expect("selection state should replay");

        assert_eq!(
            tree_state
                .expanded_paths()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            ["/photos", "/photos/trip"]
        );
        assert_eq!(reopened.config().ui_state.backup_tree_scroll_offset_px, 144);
        assert_eq!(selection_state.view_id(), INDICATED_ITEMS_VIEW_ID);
        assert_eq!(selection_state.selected_paths(), ["/photos/trip/pic.jpg"]);
    }

    #[test]
    fn reopening_project_restores_panel_layout_state() {
        let dir = tempdir().expect("tempdir should work");
        let project_path = dir.path().join("project");
        std::fs::create_dir(&project_path).expect("project dir should create");

        let mut project =
            AnnicurationProject::create(&project_path).expect("project create should work");
        let changed = project
            .set_panel_layout(Some(AnnicurationPanelLayoutNode {
                variant: "container".to_string(),
                pane: None,
                kind: Some("horizontal".to_string()),
                children: Some(vec![
                    AnnicurationPanelLayoutNode {
                        variant: "pane".to_string(),
                        pane: Some("backup_tree".to_string()),
                        kind: None,
                        children: None,
                    },
                    AnnicurationPanelLayoutNode {
                        variant: "pane".to_string(),
                        pane: Some("preview_workspace".to_string()),
                        kind: None,
                        children: None,
                    },
                ]),
            }))
            .expect("panel layout write should work");

        assert!(changed);

        let reopened = AnnicurationProject::open(&project_path).expect("reopen should work");
        assert_eq!(
            reopened.config().ui_state.panel_layout,
            Some(AnnicurationPanelLayoutNode {
                variant: "container".to_string(),
                pane: None,
                kind: Some("horizontal".to_string()),
                children: Some(vec![
                    AnnicurationPanelLayoutNode {
                        variant: "pane".to_string(),
                        pane: Some("backup_tree".to_string()),
                        kind: None,
                        children: None,
                    },
                    AnnicurationPanelLayoutNode {
                        variant: "pane".to_string(),
                        pane: Some("preview_workspace".to_string()),
                        kind: None,
                        children: None,
                    },
                ]),
            })
        );
    }

    #[test]
    fn rename_preset_and_clear_indication_persist_across_reopen() {
        let dir = tempdir().expect("tempdir should work");
        let backup_path = dir.path().join("source.bkpi");
        let project_path = dir.path().join("project");
        std::fs::create_dir(&project_path).expect("project dir should create");
        std::fs::write(&backup_path, "bkpi").expect("backup placeholder should write");

        let mut project =
            AnnicurationProject::create(&project_path).expect("project create should work");
        let virtual_path = VirtualPath::default()
            .resolve("/album")
            .expect("path should parse");

        project
            .rename_indication_preset("keep", "archive")
            .expect("rename should work");
        project
            .change_indication(
                &virtual_path,
                "archive",
                IndicationPolarity::Applied,
                &backup_path,
            )
            .expect("indication write should work");
        project
            .clear_indication(&virtual_path, "archive", &backup_path)
            .expect("clear should work");

        let reopened = AnnicurationProject::open(&project_path).expect("reopen should work");
        assert!(
            reopened
                .config()
                .indication_presets
                .iter()
                .any(|preset| preset == "archive")
        );
        assert!(
            reopened
                .projection()
                .indications_for_path(&virtual_path)
                .is_none_or(BTreeMap::is_empty)
        );
    }

    #[test]
    fn projection_tracks_latest_indication_by_case_insensitive_identity() {
        let mut projection = EventProjection::default();
        let source = PathBuf::from("C:/backup/SynologyHyperBackup.bkpi");
        projection.apply(&ProjectEvent::IndicationChanged {
            occurred_at: now_timestamp(),
            virtual_path: "/photo.jpg".to_string(),
            indication: "Keep".to_string(),
            polarity: IndicationPolarity::Applied,
            source_bkpi_path: source.clone(),
        });
        projection.apply(&ProjectEvent::IndicationChanged {
            occurred_at: now_timestamp(),
            virtual_path: "/photo.jpg".to_string(),
            indication: "keep".to_string(),
            polarity: IndicationPolarity::Negated,
            source_bkpi_path: source,
        });

        let path = VirtualPath::default()
            .resolve("/photo.jpg")
            .expect("path should parse");
        let projected = projection
            .indications_for_path(&path)
            .expect("path should have indications")
            .get("keep")
            .expect("keep should exist");

        assert_eq!(projected.display_indication, "keep");
        assert_eq!(projected.polarity, IndicationPolarity::Negated);
    }

    #[test]
    fn projection_removes_indication_after_clear_event() {
        let mut projection = EventProjection::default();
        let source = PathBuf::from("C:/backup/SynologyHyperBackup.bkpi");
        projection.apply(&ProjectEvent::IndicationChanged {
            occurred_at: now_timestamp(),
            virtual_path: "/album".to_string(),
            indication: "Keep".to_string(),
            polarity: IndicationPolarity::Applied,
            source_bkpi_path: source.clone(),
        });
        projection.apply(&ProjectEvent::IndicationCleared {
            occurred_at: now_timestamp(),
            virtual_path: "/album".to_string(),
            indication: "keep".to_string(),
            source_bkpi_path: source,
        });

        let path = VirtualPath::default()
            .resolve("/album")
            .expect("path should parse");
        assert!(projection.indications_for_path(&path).is_none());
    }
}
