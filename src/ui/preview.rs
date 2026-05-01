use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use eframe::egui;
use eyre::Context;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;

const DEFAULT_MAX_PREVIEW_CACHE_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_MAX_PREVIEW_FILE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_PREVIEW_SLOT_COUNT: usize = 4;

#[derive(Debug)]
pub struct PreviewWorkspaceState {
    pinned_slots: Vec<PreviewSlot>,
}

#[derive(Debug, Default)]
struct PreviewSlot {
    assigned_path: Option<String>,
}

impl Default for PreviewWorkspaceState {
    fn default() -> Self {
        Self {
            pinned_slots: (0..DEFAULT_PREVIEW_SLOT_COUNT)
                .map(|_| PreviewSlot::default())
                .collect(),
        }
    }
}

impl PreviewWorkspaceState {
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.pinned_slots.len()
    }

    #[must_use]
    pub fn slot_path(&self, slot_index: usize) -> Option<VirtualPath> {
        self.pinned_slots
            .get(slot_index)
            .and_then(|slot| slot.assigned_path.as_deref())
            .and_then(path_from_rendered)
    }

    pub fn assign_next_available(&mut self, path: &VirtualPath) {
        let key = path.render();
        if self
            .pinned_slots
            .iter()
            .any(|slot| slot.assigned_path.as_deref() == Some(key.as_str()))
        {
            return;
        }

        if let Some(slot) = self
            .pinned_slots
            .iter_mut()
            .find(|slot| slot.assigned_path.is_none())
        {
            slot.assigned_path = Some(key);
            return;
        }

        if let Some(slot) = self.pinned_slots.first_mut() {
            slot.assigned_path = Some(key);
        }
    }

    pub fn clear_slot(&mut self, slot_index: usize) {
        if let Some(slot) = self.pinned_slots.get_mut(slot_index) {
            slot.assigned_path = None;
        }
    }
}

pub struct PreviewCache {
    max_cache_bytes: usize,
    max_preview_file_bytes: u64,
    used_bytes: usize,
    entries: BTreeMap<String, PreviewCacheEntry>,
    lru: VecDeque<String>,
}

struct PreviewCacheEntry {
    bytes: Arc<[u8]>,
    byte_len: usize,
    texture: Option<egui::TextureHandle>,
    image_size: Option<[usize; 2]>,
}

#[derive(Clone, Copy, Debug)]
pub struct PreviewCacheStats {
    pub entry_count: usize,
    pub used_bytes: usize,
    pub max_cache_bytes: usize,
    pub max_preview_file_bytes: u64,
}

#[derive(Clone)]
pub struct PreviewImage {
    pub texture: egui::TextureHandle,
    pub image_size: [usize; 2],
    pub byte_len: usize,
}

pub enum PreviewLoadResult {
    Directory,
    UnsupportedType(String),
    TooLarge { size: u64, max_size: u64 },
    Error(String),
    Image(PreviewImage),
}

impl Default for PreviewCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_PREVIEW_CACHE_BYTES,
            DEFAULT_MAX_PREVIEW_FILE_BYTES,
        )
    }
}

impl std::fmt::Debug for PreviewCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewCache")
            .field("max_cache_bytes", &self.max_cache_bytes)
            .field("max_preview_file_bytes", &self.max_preview_file_bytes)
            .field("used_bytes", &self.used_bytes)
            .field("entry_count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl PreviewCache {
    #[must_use]
    pub fn new(max_cache_bytes: usize, max_preview_file_bytes: u64) -> Self {
        Self {
            max_cache_bytes,
            max_preview_file_bytes,
            used_bytes: 0,
            entries: BTreeMap::new(),
            lru: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn stats(&self) -> PreviewCacheStats {
        PreviewCacheStats {
            entry_count: self.entries.len(),
            used_bytes: self.used_bytes,
            max_cache_bytes: self.max_cache_bytes,
            max_preview_file_bytes: self.max_preview_file_bytes,
        }
    }

    #[must_use]
    pub fn cached_bytes(&self, path: &VirtualPath) -> Option<Arc<[u8]>> {
        self.entries
            .get(&path.render())
            .map(|entry| Arc::clone(&entry.bytes))
    }

    // ui[impl preview.supports-image-files]
    // ui[impl preview.cache.bounds-memory-use]
    pub fn load_preview_for_entry(
        &mut self,
        ctx: &egui::Context,
        archive: &BackupArchive,
        path: &VirtualPath,
        entry: &DirectoryEntry,
    ) -> PreviewLoadResult {
        if entry.kind != EntryKind::File {
            return PreviewLoadResult::Directory;
        }

        if !is_previewable_image_name(&entry.name) {
            return PreviewLoadResult::UnsupportedType(
                "Only image previews are enabled for now.".to_string(),
            );
        }

        if entry.size > self.max_preview_file_bytes {
            return PreviewLoadResult::TooLarge {
                size: entry.size,
                max_size: self.max_preview_file_bytes,
            };
        }

        let bytes = match self.get_or_load_file_bytes(archive, path) {
            Ok(bytes) => bytes,
            Err(error) => return PreviewLoadResult::Error(error.to_string()),
        };

        let key = path.render();
        let max_texture_side = ctx.input(|input| input.max_texture_side);
        let preview_image = if let Some(entry) = self.entries.get_mut(&key) {
            if let Some(texture) = entry.texture.clone() {
                PreviewImage {
                    texture,
                    image_size: entry.image_size.unwrap_or([0, 0]),
                    byte_len: entry.byte_len,
                }
            } else {
                let (color_image, image_size) = match decode_image(bytes.as_ref(), max_texture_side)
                {
                    Ok(decoded) => decoded,
                    Err(error) => return PreviewLoadResult::Error(error.to_string()),
                };
                let texture = ctx.load_texture(
                    format!("preview:{key}"),
                    color_image,
                    egui::TextureOptions::LINEAR,
                );
                entry.texture = Some(texture.clone());
                entry.image_size = Some(image_size);
                PreviewImage {
                    texture,
                    image_size,
                    byte_len: entry.byte_len,
                }
            }
        } else {
            return PreviewLoadResult::Error(
                "Preview cache lost the loaded file bytes unexpectedly.".to_string(),
            );
        };

        self.touch(&key);
        PreviewLoadResult::Image(preview_image)
    }

    // ui[impl preview.cache.reuses-loaded-file-bytes]
    pub fn get_or_load_file_bytes(
        &mut self,
        archive: &BackupArchive,
        path: &VirtualPath,
    ) -> eyre::Result<Arc<[u8]>> {
        self.get_or_load_file_bytes_with(path, || archive.read_virtual_file_bytes(path))
    }

    fn get_or_load_file_bytes_with(
        &mut self,
        path: &VirtualPath,
        loader: impl FnOnce() -> eyre::Result<Vec<u8>>,
    ) -> eyre::Result<Arc<[u8]>> {
        let key = path.render();
        if let Some(bytes) = self.cached_bytes(path) {
            self.touch(&key);
            return Ok(bytes);
        }

        let bytes = loader()?;
        let byte_len = bytes.len();
        self.ensure_capacity_for(byte_len);

        let bytes = Arc::<[u8]>::from(bytes);
        self.entries.insert(
            key.clone(),
            PreviewCacheEntry {
                bytes: Arc::clone(&bytes),
                byte_len,
                texture: None,
                image_size: None,
            },
        );
        self.used_bytes += byte_len;
        self.touch(&key);
        Ok(bytes)
    }

    fn ensure_capacity_for(&mut self, incoming_bytes: usize) {
        while self.used_bytes + incoming_bytes > self.max_cache_bytes {
            let Some(oldest_key) = self.lru.pop_front() else {
                break;
            };
            if let Some(oldest) = self.entries.remove(&oldest_key) {
                self.used_bytes = self.used_bytes.saturating_sub(oldest.byte_len);
            }
        }
    }

    fn touch(&mut self, key: &str) {
        self.lru.retain(|existing| existing != key);
        self.lru.push_back(key.to_string());
    }
}

fn path_from_rendered(path: &str) -> Option<VirtualPath> {
    VirtualPath::default().resolve(path).ok()
}

fn is_previewable_image_name(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, extension)| extension)
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "bmp" | "gif" | "jpeg" | "jpg" | "png" | "webp"
            )
        })
}

fn decode_image(
    bytes: &[u8],
    max_texture_side: usize,
) -> eyre::Result<(egui::ColorImage, [usize; 2])> {
    let decoded = image::load_from_memory(bytes).wrap_err("Failed to decode preview image")?;
    let rgba = decoded.to_rgba8();
    let image_size = [rgba.width() as usize, rgba.height() as usize];
    if image_size[0] > max_texture_side || image_size[1] > max_texture_side {
        eyre::bail!(
            "Image is too large for the current GPU texture limit: {}x{} exceeds {}",
            image_size[0],
            image_size[1],
            max_texture_side,
        );
    }

    Ok((
        egui::ColorImage::from_rgba_unmultiplied(image_size, rgba.as_raw()),
        image_size,
    ))
}

#[cfg(test)]
mod tests {
    use super::PreviewCache;
    use crate::hyper::VirtualPath;
    use std::cell::Cell;
    use std::sync::Arc;

    #[test]
    fn preview_cache_reuses_loaded_bytes() {
        let path = VirtualPath::default()
            .resolve("/video/preview.png")
            .expect("path should resolve");
        let load_count = Cell::new(0);
        let mut cache = PreviewCache::new(1024, 1024);

        let first = cache
            .get_or_load_file_bytes_with(&path, || {
                load_count.set(load_count.get() + 1);
                Ok(vec![1, 2, 3, 4])
            })
            .expect("first load should succeed");
        let second = cache
            .get_or_load_file_bytes_with(&path, || {
                load_count.set(load_count.get() + 1);
                Ok(vec![9, 9, 9, 9])
            })
            .expect("second load should reuse cached bytes");

        assert_eq!(load_count.get(), 1);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn preview_cache_evicts_oldest_entries_when_full() {
        let first = VirtualPath::default()
            .resolve("/a.png")
            .expect("path should resolve");
        let second = VirtualPath::default()
            .resolve("/b.png")
            .expect("path should resolve");
        let third = VirtualPath::default()
            .resolve("/c.png")
            .expect("path should resolve");
        let mut cache = PreviewCache::new(5, 5);

        cache
            .get_or_load_file_bytes_with(&first, || Ok(vec![1, 1]))
            .expect("first insert should succeed");
        cache
            .get_or_load_file_bytes_with(&second, || Ok(vec![2, 2]))
            .expect("second insert should succeed");
        cache
            .get_or_load_file_bytes_with(&third, || Ok(vec![3, 3]))
            .expect("third insert should trigger eviction");

        assert!(cache.cached_bytes(&first).is_none());
        assert!(cache.cached_bytes(&second).is_some());
        assert!(cache.cached_bytes(&third).is_some());
    }
}
