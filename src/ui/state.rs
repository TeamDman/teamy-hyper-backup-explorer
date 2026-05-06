use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use crate::ui::preview::PreviewCache;
use eframe::egui;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use tracing::info_span;

#[derive(Debug, Default)]
pub struct HyperBackupUiState {
    backup_tree: BackupTreeState,
    preview_cache: PreviewCache,
    preview_workspace: PreviewWorkspaceState,
    indicated_items_flatten: bool,
}

impl HyperBackupUiState {
    #[must_use]
    pub fn backup_tree(&self) -> &BackupTreeState {
        &self.backup_tree
    }

    pub fn backup_tree_mut(&mut self) -> &mut BackupTreeState {
        &mut self.backup_tree
    }

    #[must_use]
    pub fn preview_cache(&self) -> &PreviewCache {
        &self.preview_cache
    }

    pub fn preview_cache_mut(&mut self) -> &mut PreviewCache {
        &mut self.preview_cache
    }

    pub fn preview_cache_and_workspace_mut(
        &mut self,
    ) -> (&mut PreviewCache, &mut PreviewWorkspaceState) {
        (&mut self.preview_cache, &mut self.preview_workspace)
    }

    pub fn backup_tree_preview_cache_and_workspace(
        &mut self,
    ) -> (&BackupTreeState, &mut PreviewCache, &PreviewWorkspaceState) {
        (
            &self.backup_tree,
            &mut self.preview_cache,
            &self.preview_workspace,
        )
    }

    pub fn backup_tree_and_indicated_items_flatten_mut(
        &mut self,
    ) -> (&mut BackupTreeState, &mut bool) {
        (&mut self.backup_tree, &mut self.indicated_items_flatten)
    }
}

#[derive(Debug, Clone)]
pub struct PreviewWorkspaceState {
    focused_path: Option<String>,
    focused_image: Option<FocusedPreviewImage>,
    zoom_factor: f32,
    pan: egui::Vec2,
    transform: PreviewImageTransform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusedPreviewImage {
    path: String,
    image_size: [usize; 2],
    byte_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewImageTransform {
    uv_corners: [egui::Pos2; 4],
}

impl Default for PreviewWorkspaceState {
    fn default() -> Self {
        Self {
            focused_path: None,
            focused_image: None,
            zoom_factor: 1.0,
            pan: egui::Vec2::ZERO,
            transform: PreviewImageTransform::default(),
        }
    }
}

impl PreviewWorkspaceState {
    pub fn sync_to_path(&mut self, path: &VirtualPath) {
        let path_key = path.render();
        if self.focused_path.as_deref() != Some(path_key.as_str()) {
            self.focused_path = Some(path_key);
            self.zoom_factor = 1.0;
            self.pan = egui::Vec2::ZERO;
            self.transform = PreviewImageTransform::default();
        }
    }

    pub fn sync_to_image(&mut self, path: &VirtualPath, image_size: [usize; 2], byte_len: usize) {
        self.sync_to_path(path);
        let focused_image = FocusedPreviewImage {
            path: path.render(),
            image_size,
            byte_len,
        };
        if self.focused_image.as_ref() != Some(&focused_image) {
            self.focused_image = Some(focused_image);
            self.zoom_factor = 1.0;
            self.pan = egui::Vec2::ZERO;
            self.transform = PreviewImageTransform::default();
        }
    }

    #[must_use]
    pub fn zoom_factor(&self) -> f32 {
        self.zoom_factor
    }

    #[must_use]
    pub fn pan(&self) -> egui::Vec2 {
        self.pan
    }

    pub fn set_view(&mut self, zoom_factor: f32, pan: egui::Vec2) {
        self.zoom_factor = zoom_factor.clamp(1.0, 24.0);
        self.pan = pan;
    }

    #[must_use]
    pub fn transform(&self) -> PreviewImageTransform {
        self.transform
    }

    #[must_use]
    pub fn focused_path(&self) -> Option<&str> {
        self.focused_path.as_deref()
    }

    pub fn rotate_left(&mut self) {
        self.transform.rotate_left();
    }

    pub fn rotate_right(&mut self) {
        self.transform.rotate_right();
    }

    pub fn flip_horizontally(&mut self) {
        self.transform.flip_horizontally();
    }

    pub fn flip_vertically(&mut self) {
        self.transform.flip_vertically();
    }
}

impl Default for PreviewImageTransform {
    fn default() -> Self {
        Self {
            uv_corners: canonical_uv_corners(),
        }
    }
}

impl PreviewImageTransform {
    #[must_use]
    pub fn uv_corners(&self) -> [egui::Pos2; 4] {
        self.uv_corners
    }

    #[must_use]
    pub fn swaps_axes(&self) -> bool {
        (self.uv_corners[0].x - self.uv_corners[1].x).abs() < f32::EPSILON
    }

    fn rotate_left(&mut self) {
        self.uv_corners = [
            self.uv_corners[1],
            self.uv_corners[2],
            self.uv_corners[3],
            self.uv_corners[0],
        ];
    }

    fn rotate_right(&mut self) {
        self.uv_corners = [
            self.uv_corners[3],
            self.uv_corners[0],
            self.uv_corners[1],
            self.uv_corners[2],
        ];
    }

    fn flip_horizontally(&mut self) {
        self.uv_corners = [
            self.uv_corners[1],
            self.uv_corners[0],
            self.uv_corners[3],
            self.uv_corners[2],
        ];
    }

    fn flip_vertically(&mut self) {
        self.uv_corners = [
            self.uv_corners[3],
            self.uv_corners[2],
            self.uv_corners[1],
            self.uv_corners[0],
        ];
    }
}

const fn canonical_uv_corners() -> [egui::Pos2; 4] {
    [
        egui::pos2(0.0, 0.0),
        egui::pos2(1.0, 0.0),
        egui::pos2(1.0, 1.0),
        egui::pos2(0.0, 1.0),
    ]
}

#[derive(Debug)]
pub struct BackupTreeState {
    loaded_directories: BTreeMap<String, DirectoryLoadState>,
    expanded_paths: BTreeSet<String>,
    auto_expand_pending_paths: BTreeSet<String>,
    loading_directories: BTreeSet<String>,
    selected_entries: BTreeMap<String, SelectedEntry>,
    selection_order: Vec<String>,
    selection_anchor: Option<String>,
    latest_selected: Option<String>,
    pending_selection: Option<String>,
    scroll_offset_y: f32,
    show_only_supported_items: bool,
    flatten_enabled: bool,
}

impl Default for BackupTreeState {
    fn default() -> Self {
        Self {
            loaded_directories: BTreeMap::new(),
            expanded_paths: BTreeSet::new(),
            auto_expand_pending_paths: BTreeSet::new(),
            loading_directories: BTreeSet::new(),
            selected_entries: BTreeMap::new(),
            selection_order: Vec::new(),
            selection_anchor: None,
            latest_selected: None,
            pending_selection: None,
            scroll_offset_y: 0.0,
            show_only_supported_items: true,
            flatten_enabled: false,
        }
    }
}

#[derive(Debug, Clone)]
enum DirectoryLoadState {
    Loaded(Vec<DirectoryEntry>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedEntry {
    path: VirtualPath,
    entry: DirectoryEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRequest {
    pub toggle: bool,
    pub range: bool,
}

#[derive(Debug, Clone)]
pub struct VisibleTreeEntry {
    path: VirtualPath,
    entry: DirectoryEntry,
    depth: usize,
}

impl SelectedEntry {
    #[must_use]
    pub fn path(&self) -> &VirtualPath {
        &self.path
    }

    #[must_use]
    pub fn entry(&self) -> &DirectoryEntry {
        &self.entry
    }
}

impl VisibleTreeEntry {
    #[must_use]
    pub fn path(&self) -> &VirtualPath {
        &self.path
    }

    #[must_use]
    pub fn entry(&self) -> &DirectoryEntry {
        &self.entry
    }

    #[must_use]
    pub fn depth(&self) -> usize {
        self.depth
    }
}

impl BackupTreeState {
    pub fn select_only(&mut self, path: VirtualPath, entry: DirectoryEntry) {
        let key = path.render();
        self.clear_selection();
        self.upsert_selection(path, entry);
        self.latest_selected = Some(key.clone());
        self.selection_anchor = Some(key);
        self.pending_selection = None;
    }

    pub fn ensure_loaded(&mut self, archive: &BackupArchive, path: &VirtualPath) -> bool {
        self.ensure_loaded_with(path, |path| archive.list_directory(path))
    }

    // ui[impl tree.lazy-expansion]
    pub fn ensure_loaded_with(
        &mut self,
        path: &VirtualPath,
        loader: impl FnOnce(&VirtualPath) -> eyre::Result<Vec<DirectoryEntry>>,
    ) -> bool {
        let key = path.render();
        if self.loaded_directories.contains_key(&key) {
            return false;
        }

        let load_state = match loader(path) {
            Ok(entries) => DirectoryLoadState::Loaded(entries),
            Err(error) => DirectoryLoadState::Failed(error.to_string()),
        };

        self.loaded_directories.insert(key, load_state);
        true
    }

    #[must_use]
    pub fn load_error(&self, path: &VirtualPath) -> Option<&str> {
        match self.loaded_directories.get(&path.render()) {
            Some(DirectoryLoadState::Failed(error)) => Some(error.as_str()),
            Some(DirectoryLoadState::Loaded(_)) | None => None,
        }
    }

    // ui[impl tree.supports-selection]
    // ui[impl tree.supports-discontinuous-multi-selection]
    // ui[impl tree.supports-range-selection]
    pub fn apply_selection(
        &mut self,
        path: &VirtualPath,
        entry: &DirectoryEntry,
        request: SelectionRequest,
        visible_entries: &[VisibleTreeEntry],
    ) {
        self.pending_selection = None;
        let key = path.render();

        if request.range {
            self.select_range(path, visible_entries, request.toggle);
            return;
        }

        if request.toggle {
            if self.selected_entries.contains_key(&key) {
                self.remove_selection(&key);
            } else {
                self.upsert_selection(path.clone(), entry.clone());
                self.latest_selected = Some(key.clone());
            }
            self.selection_anchor = Some(key);
            return;
        }

        self.clear_selection();
        self.upsert_selection(path.clone(), entry.clone());
        self.latest_selected = Some(key.clone());
        self.selection_anchor = Some(key);
    }

    #[must_use]
    pub fn most_recently_selected_entry(&self) -> Option<&SelectedEntry> {
        self.latest_selected
            .as_ref()
            .and_then(|key| self.selected_entries.get(key))
    }

    #[must_use]
    pub fn selected_entries(&self) -> Vec<SelectedEntry> {
        self.selection_order
            .iter()
            .filter_map(|key| self.selected_entries.get(key).cloned())
            .collect()
    }

    pub fn restore_selection(&mut self, entries: &[SelectedEntry]) {
        self.clear_selection();
        self.pending_selection = None;
        for selected_entry in entries {
            self.upsert_selection(selected_entry.path.clone(), selected_entry.entry.clone());
        }
        self.latest_selected = entries.last().map(|entry| entry.path.render());
        self.selection_anchor = entries.first().map(|entry| entry.path.render());
    }

    #[must_use]
    pub fn selection_count(&self) -> usize {
        self.selected_entries.len()
    }

    #[must_use]
    pub fn is_selected(&self, path: &VirtualPath) -> bool {
        self.selected_entries.contains_key(&path.render())
    }

    #[must_use]
    pub fn is_pending_selection(&self, path: &VirtualPath) -> bool {
        self.pending_selection.as_deref() == Some(path.render().as_str())
    }

    #[must_use]
    pub fn pending_selection_path(&self) -> Option<&str> {
        self.pending_selection.as_deref()
    }

    pub fn set_pending_selection(&mut self, path: &VirtualPath) {
        self.pending_selection = Some(path.render());
    }

    pub fn clear_pending_selection(&mut self) {
        self.pending_selection = None;
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "selection restore probe is exercised in tests")
    )]
    pub fn try_restore_selection_path(&mut self, path: &VirtualPath) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let parent = path.parent().unwrap_or_default();
        let Some(entry) = self.find_loaded_child_entry(&parent, name) else {
            return false;
        };
        self.select_only(path.clone(), entry);
        true
    }

    pub fn restore_selection_paths(&mut self, paths: &[VirtualPath]) -> usize {
        let entries = paths
            .iter()
            .filter_map(|path| self.resolve_selection_entry(path))
            .collect::<Vec<_>>();
        let count = entries.len();
        if count > 0 {
            self.restore_selection(&entries);
        }
        count
    }

    fn resolve_selection_entry(&self, path: &VirtualPath) -> Option<SelectedEntry> {
        let name = path.file_name()?;
        let parent = path.parent().unwrap_or_default();
        let entry = self.find_loaded_child_entry(&parent, name)?;
        Some(SelectedEntry {
            path: path.clone(),
            entry,
        })
    }

    #[must_use]
    pub fn show_only_supported_items(&self) -> bool {
        self.show_only_supported_items
    }

    pub fn set_show_only_supported_items(&mut self, value: bool) {
        self.show_only_supported_items = value;
    }

    #[must_use]
    pub fn flatten_enabled(&self) -> bool {
        self.flatten_enabled
    }

    pub fn set_flatten_enabled(&mut self, value: bool) {
        self.flatten_enabled = value;
    }

    #[must_use]
    pub fn is_expanded(&self, path: &VirtualPath) -> bool {
        path.render() == "/" || self.flatten_enabled || self.expanded_paths.contains(&path.render())
    }

    pub fn apply_directory_load_result(
        &mut self,
        path: &VirtualPath,
        result: Result<Vec<DirectoryEntry>, String>,
    ) {
        self.loading_directories.remove(&path.render());
        let load_state = match result {
            Ok(entries) => DirectoryLoadState::Loaded(entries),
            Err(error) => DirectoryLoadState::Failed(error),
        };
        self.loaded_directories.insert(path.render(), load_state);
    }

    #[must_use]
    pub fn sibling_size_fraction(&self, path: &VirtualPath, entry: &DirectoryEntry) -> Option<f32> {
        if entry.size == 0 {
            return None;
        }
        let parent = path.parent().unwrap_or_default();
        let DirectoryLoadState::Loaded(entries) = self.loaded_directories.get(&parent.render())?
        else {
            return None;
        };
        let total_size = entries.iter().map(|sibling| sibling.size).sum::<u64>();
        if total_size == 0 {
            return None;
        }
        Some((u64_to_f32(entry.size) / u64_to_f32(total_size)).clamp(0.0, 1.0))
    }

    pub fn toggle_expanded(&mut self, archive: &BackupArchive, path: &VirtualPath) {
        self.toggle_expanded_with(path, |path| archive.list_directory(path));
    }

    pub fn expand_loaded_ancestors(&mut self, archive: &BackupArchive, path: &VirtualPath) {
        self.expand_loaded_ancestors_with(path, |path| archive.list_directory(path));
    }

    pub fn expand_loaded_ancestors_with(
        &mut self,
        path: &VirtualPath,
        mut loader: impl FnMut(&VirtualPath) -> eyre::Result<Vec<DirectoryEntry>>,
    ) {
        let mut ancestors = Vec::new();
        let mut cursor = path.parent();
        while let Some(parent) = cursor {
            ancestors.push(parent.clone());
            cursor = parent.parent();
        }
        ancestors.reverse();

        for ancestor in ancestors {
            self.ensure_loaded_with(&ancestor, |path| loader(path));
            if ancestor.render() != "/" {
                self.expanded_paths.insert(ancestor.render());
            }
        }
    }

    pub fn toggle_expanded_with(
        &mut self,
        path: &VirtualPath,
        loader: impl FnOnce(&VirtualPath) -> eyre::Result<Vec<DirectoryEntry>>,
    ) {
        let key = path.render();
        if key == "/" {
            return;
        }

        if self.expanded_paths.remove(&key) {
            return;
        }

        self.ensure_loaded_with(path, loader);
        self.expanded_paths.insert(key);
    }

    pub fn prepare_async_restore(&mut self, expanded_paths: &[String], scroll_offset_y: f32) {
        self.expanded_paths.clear();
        self.loading_directories.clear();
        self.auto_expand_pending_paths = expanded_paths
            .iter()
            .map(|path| path.trim_matches('/'))
            .filter(|path| !path.is_empty())
            .map(|path| format!("/{path}"))
            .collect();
        self.scroll_offset_y = scroll_offset_y.max(0.0);
    }

    pub fn mark_directory_loading(&mut self, path: &VirtualPath) {
        let key = path.render();
        self.expanded_paths.insert(key.clone());
        self.loading_directories.insert(key);
    }

    pub fn mark_directory_restored(&mut self, path: &VirtualPath) {
        let key = path.render();
        self.expanded_paths.insert(key.clone());
        self.loading_directories.remove(&key);
        self.auto_expand_pending_paths.remove(&key);
    }

    pub fn mark_directory_restore_failed(&mut self, path: &VirtualPath) {
        let key = path.render();
        self.expanded_paths.insert(key.clone());
        self.loading_directories.remove(&key);
        self.auto_expand_pending_paths.remove(&key);
    }

    pub fn finish_async_restore(&mut self) {
        self.loading_directories.clear();
    }

    #[must_use]
    pub fn is_auto_expand_pending(&self, path: &VirtualPath) -> bool {
        self.auto_expand_pending_paths.contains(&path.render())
    }

    #[must_use]
    pub fn is_directory_loading(&self, path: &VirtualPath) -> bool {
        self.loading_directories.contains(&path.render())
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "synchronous restore helper remains for tests")
    )]
    #[cfg_attr(
        test,
        expect(
            dead_code,
            reason = "synchronous restore helper remains unused outside focused tests"
        )
    )]
    pub fn restore_persisted_view(
        &mut self,
        archive: &BackupArchive,
        expanded_paths: &[String],
        scroll_offset_y: f32,
    ) {
        let _span = info_span!(
            "restore_backup_tree_persisted_view",
            expanded_path_count = expanded_paths.len(),
            scroll_offset_y
        )
        .entered();
        self.expanded_paths = expanded_paths
            .iter()
            .filter(|path| path.as_str() != "/")
            .cloned()
            .collect();
        self.scroll_offset_y = scroll_offset_y.max(0.0);
        let root = VirtualPath::default();
        info_span!("restore_backup_tree_root_directory").in_scope(|| {
            self.ensure_loaded_with(&root, |path| archive.list_directory(path));
        });

        let mut sorted_paths = expanded_paths.to_vec();
        info_span!("sort_persisted_expanded_paths").in_scope(|| {
            sorted_paths.sort_by_key(|path| path.matches('/').count());
        });

        info_span!(
            "restore_expanded_tree_paths",
            path_count = sorted_paths.len()
        )
        .in_scope(|| {
            for rendered_path in sorted_paths {
                let trimmed = rendered_path.trim_matches('/');
                if trimmed.is_empty() {
                    continue;
                }

                let mut current = VirtualPath::default();
                for component in trimmed.split('/') {
                    if component.is_empty() {
                        continue;
                    }

                    let Some(child_entry) = self.find_loaded_child_entry(&current, component)
                    else {
                        break;
                    };
                    let Ok(next) = current.resolve(component) else {
                        break;
                    };

                    if !self.loaded_directories.contains_key(&next.render()) {
                        if current == root || child_entry.name_id().is_none() {
                            self.ensure_loaded_with(&next, |path| archive.list_directory(path));
                        } else {
                            self.ensure_loaded_with(&next, |_| {
                                archive.list_directory_from_entry(&next, &child_entry)
                            });
                        }
                    }

                    current = next;
                }
            }
        });
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "synchronous restore helper remains for tests")
    )]
    pub fn restore_persisted_view_with(
        &mut self,
        expanded_paths: &[String],
        scroll_offset_y: f32,
        loader: impl Fn(&VirtualPath) -> eyre::Result<Vec<DirectoryEntry>>,
    ) {
        let _span = info_span!(
            "restore_backup_tree_persisted_view_with",
            expanded_path_count = expanded_paths.len(),
            scroll_offset_y
        )
        .entered();
        self.expanded_paths = expanded_paths
            .iter()
            .filter(|path| path.as_str() != "/")
            .cloned()
            .collect();
        self.scroll_offset_y = scroll_offset_y.max(0.0);
        let root = VirtualPath::default();
        info_span!("restore_backup_tree_root_directory").in_scope(|| {
            self.ensure_loaded_with(&root, &loader);
        });

        let mut sorted_paths = expanded_paths.to_vec();
        info_span!("sort_persisted_expanded_paths").in_scope(|| {
            sorted_paths.sort_by_key(|path| path.matches('/').count());
        });

        info_span!(
            "restore_expanded_tree_paths",
            path_count = sorted_paths.len()
        )
        .in_scope(|| {
            for rendered_path in sorted_paths {
                let trimmed = rendered_path.trim_matches('/');
                if trimmed.is_empty() {
                    continue;
                }

                let mut current = VirtualPath::default();
                for component in trimmed.split('/') {
                    if component.is_empty() {
                        continue;
                    }
                    self.ensure_loaded_with(&current, &loader);
                    let Ok(next) = current.resolve(component) else {
                        break;
                    };
                    self.ensure_loaded_with(&next, &loader);
                    current = next;
                }
            }
        });
    }

    #[must_use]
    pub fn scroll_offset_y(&self) -> f32 {
        self.scroll_offset_y
    }

    pub fn set_scroll_offset_y(&mut self, scroll_offset_y: f32) {
        self.scroll_offset_y = scroll_offset_y.max(0.0);
    }

    fn find_loaded_child_entry(
        &self,
        parent: &VirtualPath,
        child_name: &str,
    ) -> Option<DirectoryEntry> {
        let DirectoryLoadState::Loaded(entries) = self.loaded_directories.get(&parent.render())?
        else {
            return None;
        };

        if let Some(entry) = entries.iter().find(|entry| entry.name == child_name) {
            return Some(entry.clone());
        }

        let mut case_insensitive_matches = entries
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(child_name));
        let first_match = case_insensitive_matches.next()?.clone();
        if case_insensitive_matches.next().is_some() {
            return None;
        }

        Some(first_match)
    }

    #[must_use]
    pub fn visible_entries(&self) -> Vec<VisibleTreeEntry> {
        let mut visible_entries = Vec::new();
        self.collect_visible_entries(&VirtualPath::default(), 0, &mut visible_entries);
        visible_entries
    }

    fn collect_visible_entries(
        &self,
        path: &VirtualPath,
        depth: usize,
        visible_entries: &mut Vec<VisibleTreeEntry>,
    ) {
        let Some(DirectoryLoadState::Loaded(entries)) = self.loaded_directories.get(&path.render())
        else {
            return;
        };

        for entry in entries {
            let child_path = path
                .resolve(&entry.name)
                .expect("directory entry names should resolve from their parent path");
            visible_entries.push(VisibleTreeEntry {
                path: child_path.clone(),
                entry: entry.clone(),
                depth,
            });

            if entry.kind == EntryKind::Directory && self.is_expanded(&child_path) {
                self.collect_visible_entries(&child_path, depth + 1, visible_entries);
            }
        }
    }

    fn select_range(
        &mut self,
        clicked_path: &VirtualPath,
        visible_entries: &[VisibleTreeEntry],
        add_to_existing: bool,
    ) {
        let clicked_key = clicked_path.render();
        let Some(clicked_index) = visible_entries
            .iter()
            .position(|visible_entry| visible_entry.path() == clicked_path)
        else {
            return;
        };

        let anchor_key = self
            .selection_anchor
            .clone()
            .or_else(|| self.latest_selected.clone())
            .unwrap_or_else(|| clicked_key.clone());
        let anchor_index = visible_entries
            .iter()
            .position(|visible_entry| visible_entry.path().render() == anchor_key)
            .unwrap_or(clicked_index);

        let start = anchor_index.min(clicked_index);
        let end = anchor_index.max(clicked_index);

        if !add_to_existing {
            self.clear_selection();
        }

        for visible_entry in &visible_entries[start..=end] {
            self.upsert_selection(visible_entry.path().clone(), visible_entry.entry().clone());
        }

        self.latest_selected = Some(clicked_key);
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(anchor_key);
        }
    }

    fn upsert_selection(&mut self, path: VirtualPath, entry: DirectoryEntry) {
        let key = path.render();
        if !self.selected_entries.contains_key(&key) {
            self.selection_order.push(key.clone());
        }
        self.selected_entries
            .insert(key, SelectedEntry { path, entry });
    }

    fn remove_selection(&mut self, key: &str) {
        self.selected_entries.remove(key);
        self.selection_order
            .retain(|selected_key| selected_key != key);
        if self.latest_selected.as_deref() == Some(key) {
            self.latest_selected = self.selection_order.last().cloned();
        }
        if self.selection_anchor.as_deref() == Some(key) && self.selected_entries.is_empty() {
            self.selection_anchor = None;
        }
    }

    fn clear_selection(&mut self) {
        self.selected_entries.clear();
        self.selection_order.clear();
        self.latest_selected = None;
    }
}

fn u64_to_f32(value: u64) -> f32 {
    value.to_string().parse::<f32>().unwrap_or(f32::MAX)
}

#[cfg(test)]
mod tests {
    use super::BackupTreeState;
    use super::SelectionRequest;
    use super::VisibleTreeEntry;
    use crate::hyper::DirectoryEntry;
    use crate::hyper::EntryKind;
    use crate::hyper::VirtualPath;
    use std::cell::Cell;

    #[test]
    fn backup_tree_state_loads_a_directory_only_once() {
        let root = VirtualPath::default();
        let load_count = Cell::new(0);
        let mut state = BackupTreeState::default();

        let first_load = state.ensure_loaded_with(&root, |_| {
            load_count.set(load_count.get() + 1);
            Ok(vec![directory_entry("share", EntryKind::Directory)])
        });
        let second_load = state.ensure_loaded_with(&root, |_| {
            load_count.set(load_count.get() + 1);
            Ok(vec![directory_entry("other", EntryKind::Directory)])
        });

        assert!(first_load);
        assert!(!second_load);
        assert_eq!(load_count.get(), 1);
        assert_eq!(state.visible_entries().len(), 1);
    }

    #[test]
    fn backup_tree_state_records_load_failures() {
        let root = VirtualPath::default();
        let mut state = BackupTreeState::default();

        state.ensure_loaded_with(&root, |_| Err(eyre::eyre!("boom")));

        assert_eq!(state.load_error(&root), Some("boom"));
        assert!(state.visible_entries().is_empty());
    }

    #[test]
    fn backup_tree_state_flatten_expands_loaded_descendants() {
        let root = VirtualPath::default();
        let share = root.resolve("share").expect("share should resolve");
        let mut state = BackupTreeState::default();
        state.ensure_loaded_with(&root, |_| {
            Ok(vec![directory_entry("share", EntryKind::Directory)])
        });
        state.apply_directory_load_result(
            &share,
            Ok(vec![directory_entry("movie.jpg", EntryKind::File)]),
        );

        assert_eq!(state.visible_entries().len(), 1);

        state.set_flatten_enabled(true);

        let visible_paths = state
            .visible_entries()
            .into_iter()
            .map(|entry| entry.path().render())
            .collect::<Vec<_>>();
        assert_eq!(visible_paths, vec!["/share", "/share/movie.jpg"]);
    }

    #[test]
    fn backup_tree_state_selects_nested_entries() {
        let path = VirtualPath::default()
            .resolve("/share/folder/movie.mkv")
            .expect("nested path should resolve");
        let mut state = BackupTreeState::default();
        let entry = directory_entry("movie.mkv", EntryKind::File);
        let visible_entries = vec![VisibleTreeEntry {
            path: path.clone(),
            entry: entry.clone(),
            depth: 0,
        }];

        state.apply_selection(
            &path,
            &entry,
            SelectionRequest {
                toggle: false,
                range: false,
            },
            &visible_entries,
        );

        let selected = state
            .most_recently_selected_entry()
            .expect("entry should be selected");
        assert_eq!(selected.path().render(), "/share/folder/movie.mkv");
        assert_eq!(selected.entry().name, "movie.mkv");
        assert_eq!(selected.entry().kind, EntryKind::File);
    }

    #[test]
    fn backup_tree_state_supports_discontinuous_multi_selection() {
        let root = VirtualPath::default();
        let mut state = BackupTreeState::default();
        state.ensure_loaded_with(&root, |_| {
            Ok(vec![
                directory_entry("a.txt", EntryKind::File),
                directory_entry("b.txt", EntryKind::File),
                directory_entry("c.txt", EntryKind::File),
            ])
        });
        let visible_entries = state.visible_entries();

        state.apply_selection(
            visible_entries[0].path(),
            visible_entries[0].entry(),
            SelectionRequest {
                toggle: false,
                range: false,
            },
            &visible_entries,
        );
        state.apply_selection(
            visible_entries[2].path(),
            visible_entries[2].entry(),
            SelectionRequest {
                toggle: true,
                range: false,
            },
            &visible_entries,
        );

        let selected_paths = state
            .selected_entries()
            .into_iter()
            .map(|entry| entry.path().render())
            .collect::<Vec<_>>();
        assert_eq!(selected_paths, vec!["/a.txt", "/c.txt"]);
        assert_eq!(
            state
                .most_recently_selected_entry()
                .expect("latest entry should exist")
                .path()
                .render(),
            "/c.txt"
        );
    }

    #[test]
    fn backup_tree_state_supports_shift_range_selection() {
        let root = VirtualPath::default();
        let mut state = BackupTreeState::default();
        state.ensure_loaded_with(&root, |_| {
            Ok(vec![
                directory_entry("a.txt", EntryKind::File),
                directory_entry("b.txt", EntryKind::File),
                directory_entry("c.txt", EntryKind::File),
                directory_entry("d.txt", EntryKind::File),
            ])
        });
        let visible_entries = state.visible_entries();

        state.apply_selection(
            visible_entries[1].path(),
            visible_entries[1].entry(),
            SelectionRequest {
                toggle: false,
                range: false,
            },
            &visible_entries,
        );
        state.apply_selection(
            visible_entries[3].path(),
            visible_entries[3].entry(),
            SelectionRequest {
                toggle: false,
                range: true,
            },
            &visible_entries,
        );

        let selected_paths = state
            .selected_entries()
            .into_iter()
            .map(|entry| entry.path().render())
            .collect::<Vec<_>>();
        assert_eq!(selected_paths, vec!["/b.txt", "/c.txt", "/d.txt"]);
        assert_eq!(
            state
                .most_recently_selected_entry()
                .expect("latest entry should exist")
                .path()
                .render(),
            "/d.txt"
        );
    }

    #[test]
    fn backup_tree_state_restores_expanded_paths_and_scroll() {
        let mut state = BackupTreeState::default();
        state.restore_persisted_view_with(
            &["/photos".to_string(), "/photos/trip".to_string()],
            128.0,
            |path| match path.render().as_str() {
                "/" => Ok(vec![directory_entry("photos", EntryKind::Directory)]),
                "/photos" => Ok(vec![directory_entry("trip", EntryKind::Directory)]),
                "/photos/trip" => Ok(Vec::new()),
                other => Err(eyre::eyre!("unexpected path {other}")),
            },
        );

        assert!(
            state.is_expanded(
                &VirtualPath::default()
                    .resolve("/photos")
                    .expect("photos should resolve")
            )
        );
        assert!(
            state.is_expanded(
                &VirtualPath::default()
                    .resolve("/photos/trip")
                    .expect("trip should resolve")
            )
        );
        assert_eq!(state.scroll_offset_y(), 128.0);
    }

    #[test]
    fn backup_tree_state_restore_keeps_parent_collapsed_when_only_child_was_expanded() {
        let mut state = BackupTreeState::default();
        state.restore_persisted_view_with(&["/photos/trip".to_string()], 0.0, |path| {
            match path.render().as_str() {
                "/" => Ok(vec![directory_entry("photos", EntryKind::Directory)]),
                "/photos" => Ok(vec![directory_entry("trip", EntryKind::Directory)]),
                "/photos/trip" => Ok(vec![directory_entry("pic.jpg", EntryKind::File)]),
                other => Err(eyre::eyre!("unexpected path {other}")),
            }
        });

        let photos = VirtualPath::default()
            .resolve("/photos")
            .expect("photos should resolve");
        let trip = VirtualPath::default()
            .resolve("/photos/trip")
            .expect("trip should resolve");

        assert!(!state.is_expanded(&photos));
        assert!(state.is_expanded(&trip));

        state.toggle_expanded_with(&photos, |path| match path.render().as_str() {
            "/photos" => Ok(vec![directory_entry("trip", EntryKind::Directory)]),
            other => Err(eyre::eyre!("unexpected path {other}")),
        });

        let visible_paths = state
            .visible_entries()
            .into_iter()
            .map(|entry| entry.path().render())
            .collect::<Vec<_>>();
        assert_eq!(
            visible_paths,
            ["/photos", "/photos/trip", "/photos/trip/pic.jpg"]
        );
    }

    #[test]
    fn backup_tree_state_restores_selection_once_parent_is_loaded() {
        let root = VirtualPath::default();
        let photos = root.resolve("/photos").expect("photos should resolve");
        let selected = photos.resolve("trip.jpg").expect("trip.jpg should resolve");
        let mut state = BackupTreeState::default();

        assert!(!state.try_restore_selection_path(&selected));

        state.ensure_loaded_with(&root, |_| {
            Ok(vec![directory_entry("photos", EntryKind::Directory)])
        });
        state.apply_directory_load_result(
            &photos,
            Ok(vec![directory_entry("trip.jpg", EntryKind::File)]),
        );

        assert!(state.try_restore_selection_path(&selected));
        assert_eq!(
            state
                .most_recently_selected_entry()
                .expect("selection should be restored")
                .path()
                .render(),
            "/photos/trip.jpg"
        );
    }

    #[test]
    fn backup_tree_state_restores_multiple_selection_paths_when_available() {
        let root = VirtualPath::default();
        let photos = root.resolve("/photos").expect("photos should resolve");
        let first = photos.resolve("trip.jpg").expect("trip.jpg should resolve");
        let second = photos
            .resolve("cover.jpg")
            .expect("cover.jpg should resolve");
        let mut state = BackupTreeState::default();

        state.ensure_loaded_with(&root, |_| {
            Ok(vec![directory_entry("photos", EntryKind::Directory)])
        });
        state.apply_directory_load_result(
            &photos,
            Ok(vec![
                directory_entry("trip.jpg", EntryKind::File),
                directory_entry("cover.jpg", EntryKind::File),
            ]),
        );

        assert_eq!(state.restore_selection_paths(&[first, second]), 2);
        assert_eq!(
            state
                .selected_entries()
                .into_iter()
                .map(|entry| entry.path().render())
                .collect::<Vec<_>>(),
            ["/photos/trip.jpg", "/photos/cover.jpg"]
        );
    }

    fn directory_entry(name: &str, kind: EntryKind) -> DirectoryEntry {
        DirectoryEntry {
            name: name.to_string(),
            kind,
            size: 0,
            off_virtual_file: None,
            name_id: None,
        }
    }
}
