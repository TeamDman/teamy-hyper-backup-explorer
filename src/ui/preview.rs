use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use crate::ui::cr2_preview::Cr2Orientation;
use crate::ui::cr2_preview::extract_cr2_embedded_preview;
use eframe::egui;
use eyre::Context;
use image::DynamicImage;
use image::RgbaImage;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
#[cfg(feature = "tracy")]
use tracing::debug_span;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

const DEFAULT_MAX_PREVIEW_CACHE_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_MAX_PREVIEW_FILE_BYTES: u64 = 64 * 1024 * 1024;

pub struct PreviewCache {
    max_cache_bytes: usize,
    max_preview_file_bytes: u64,
    used_bytes: usize,
    entries: BTreeMap<String, PreviewCacheEntry>,
    lru: VecDeque<String>,
}

struct PreviewCacheEntry {
    bytes: Option<Arc<[u8]>>,
    byte_len: usize,
    result: Option<PreviewLoadResult>,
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

#[derive(Clone)]
pub enum PreviewLoadResult {
    Directory,
    UnsupportedType(String),
    TooLarge { size: u64, max_size: u64 },
    Error(String),
    Image(PreviewImage),
}

#[derive(Debug)]
pub struct LoadedPreviewImage {
    bytes: Arc<[u8]>,
    byte_len: usize,
    color_image: egui::ColorImage,
    image_size: [usize; 2],
}

#[derive(Debug)]
pub enum LoadedPreviewResult {
    Directory,
    UnsupportedType(String),
    TooLarge { size: u64, max_size: u64 },
    Error(String),
    Cancelled,
    Image(LoadedPreviewImage),
}

#[derive(Clone, Debug)]
pub struct PreviewCancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl Default for PreviewCancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewCancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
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
            .and_then(|entry| entry.bytes.as_ref().map(Arc::clone))
    }

    #[must_use]
    pub fn has_cached_result(&self, path: &VirtualPath) -> bool {
        self.entries
            .get(&path.render())
            .is_some_and(|entry| entry.result.is_some())
    }

    #[must_use]
    pub fn cached_result_paths(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.result.is_some())
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn cached_result(&mut self, path: &VirtualPath) -> Option<PreviewLoadResult> {
        let key = path.render();
        let result = self
            .entries
            .get(&key)
            .and_then(|entry| entry.result.clone());
        if result.is_some() {
            self.touch(&key);
        }
        result
    }

    // ui[impl preview.supports-image-files]
    // ui[impl preview.cache.bounds-memory-use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "preview cache helper is exercised by tests")
    )]
    #[cfg_attr(
        test,
        expect(
            dead_code,
            reason = "preview cache helper remains unused outside focused tests"
        )
    )]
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

        if let Some(result) = self.cached_result(path) {
            return result;
        }

        let bytes = match self.get_or_load_file_bytes(archive, path) {
            Ok(bytes) => bytes,
            Err(error) => return PreviewLoadResult::Error(error.to_string()),
        };

        let file_name = entry.name.clone();
        let max_texture_side = ctx.input(|input| input.max_texture_side);
        let (color_image, image_size) =
            match decode_image(&file_name, bytes.as_ref(), max_texture_side) {
                Ok(decoded) => decoded,
                Err(error) => return PreviewLoadResult::Error(error.to_string()),
            };
        self.store_loaded_result(
            ctx,
            path,
            LoadedPreviewResult::Image(LoadedPreviewImage {
                byte_len: bytes.len(),
                bytes,
                color_image,
                image_size,
            }),
        )
    }

    pub fn store_loaded_result(
        &mut self,
        ctx: &egui::Context,
        path: &VirtualPath,
        loaded: LoadedPreviewResult,
    ) -> PreviewLoadResult {
        let key = path.render();
        let (bytes, byte_len, cached) = match loaded {
            LoadedPreviewResult::Directory => (None, 0, PreviewLoadResult::Directory),
            LoadedPreviewResult::UnsupportedType(reason) => {
                (None, 0, PreviewLoadResult::UnsupportedType(reason))
            }
            LoadedPreviewResult::TooLarge { size, max_size } => {
                (None, 0, PreviewLoadResult::TooLarge { size, max_size })
            }
            LoadedPreviewResult::Error(error) => (None, 0, PreviewLoadResult::Error(error)),
            LoadedPreviewResult::Cancelled => (
                None,
                0,
                PreviewLoadResult::Error("Preview load cancelled".to_string()),
            ),
            LoadedPreviewResult::Image(image) => {
                let texture = ctx.load_texture(
                    format!("preview:{key}"),
                    image.color_image,
                    egui::TextureOptions::LINEAR,
                );
                (
                    Some(image.bytes),
                    image.byte_len,
                    PreviewLoadResult::Image(PreviewImage {
                        texture,
                        image_size: image.image_size,
                        byte_len: image.byte_len,
                    }),
                )
            }
        };
        self.insert_entry(key.clone(), bytes, byte_len, Some(cached.clone()));
        self.touch(&key);
        cached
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
        let bytes = Arc::<[u8]>::from(bytes);
        self.insert_entry(key.clone(), Some(Arc::clone(&bytes)), byte_len, None);
        self.touch(&key);
        Ok(bytes)
    }

    fn insert_entry(
        &mut self,
        key: String,
        bytes: Option<Arc<[u8]>>,
        byte_len: usize,
        result: Option<PreviewLoadResult>,
    ) {
        if let Some(existing) = self.entries.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(existing.byte_len);
            self.lru.retain(|existing_key| existing_key != &key);
        }
        self.ensure_capacity_for(byte_len);
        self.entries.insert(
            key,
            PreviewCacheEntry {
                bytes,
                byte_len,
                result,
            },
        );
        self.used_bytes += byte_len;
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

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "non-cancellable preview helper is exercised by tests"
    )
)]
#[cfg_attr(
    test,
    expect(
        dead_code,
        reason = "non-cancellable preview helper remains unused outside focused tests"
    )
)]
pub fn load_preview_result(
    archive: &BackupArchive,
    path: &VirtualPath,
    entry: &DirectoryEntry,
    max_texture_side: usize,
) -> LoadedPreviewResult {
    load_preview_result_cancellable(archive, path, entry, max_texture_side, None)
}

#[cfg_attr(feature = "tracy", tracing::instrument(level = "debug", skip_all))]
pub fn load_preview_result_cancellable(
    archive: &BackupArchive,
    path: &VirtualPath,
    entry: &DirectoryEntry,
    max_texture_side: usize,
    cancel: Option<&PreviewCancellationToken>,
) -> LoadedPreviewResult {
    if entry.kind != EntryKind::File {
        return LoadedPreviewResult::Directory;
    }

    if !is_previewable_image_name(&entry.name) {
        return LoadedPreviewResult::UnsupportedType(
            "Only image previews are enabled for now.".to_string(),
        );
    }

    if entry.size > DEFAULT_MAX_PREVIEW_FILE_BYTES {
        return LoadedPreviewResult::TooLarge {
            size: entry.size,
            max_size: DEFAULT_MAX_PREVIEW_FILE_BYTES,
        };
    }

    if cancel.is_some_and(PreviewCancellationToken::is_cancelled) {
        return LoadedPreviewResult::Cancelled;
    }

    let bytes = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("read_preview_file_bytes").entered();

        match archive.read_virtual_file_bytes_from_entry_cancellable(path, entry, || {
            cancel.is_some_and(PreviewCancellationToken::is_cancelled)
        }) {
            Ok(bytes) => Arc::<[u8]>::from(bytes),
            Err(error) => return LoadedPreviewResult::Error(error.to_string()),
        }
    };

    if cancel.is_some_and(PreviewCancellationToken::is_cancelled) {
        return LoadedPreviewResult::Cancelled;
    }

    let decoded = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("decode_preview_image").entered();
        decode_image(&entry.name, bytes.as_ref(), max_texture_side)
    };

    if cancel.is_some_and(PreviewCancellationToken::is_cancelled) {
        return LoadedPreviewResult::Cancelled;
    }

    match decoded {
        Ok((color_image, image_size)) => LoadedPreviewResult::Image(LoadedPreviewImage {
            byte_len: bytes.len(),
            bytes,
            color_image,
            image_size,
        }),
        Err(error) => LoadedPreviewResult::Error(error.to_string()),
    }
}

#[must_use]
pub fn is_previewable_image_name(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, extension)| extension)
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "bmp" | "cr2" | "gif" | "jpeg" | "jpg" | "png" | "tif" | "tiff" | "webp"
            )
        })
}

/// # Errors
///
/// This function will return an error if the supplied bytes cannot be decoded as a supported preview image.
pub fn validate_previewable_file_bytes(file_name: &str, bytes: &[u8]) -> eyre::Result<()> {
    decode_dynamic_image(file_name, bytes).map(|_| ())
}

fn decode_image(
    file_name: &str,
    bytes: &[u8],
    max_texture_side: usize,
) -> eyre::Result<(egui::ColorImage, [usize; 2])> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("decode_image_to_color_image").entered();

    let decoded = decode_dynamic_image(file_name, bytes)?;
    let rgba = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("convert_dynamic_image_to_rgba8").entered();
        decoded.into_rgba8()
    };
    let image_size = [rgba.width() as usize, rgba.height() as usize];

    #[cfg(feature = "tracy")]
    let _dimension_span = debug_span!("validate_preview_texture_limits").entered();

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

fn decode_dynamic_image(file_name: &str, bytes: &[u8]) -> eyre::Result<image::DynamicImage> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("decode_dynamic_image").entered();

    if file_name
        .rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("cr2"))
    {
        let preview = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("extract_cr2_embedded_preview").entered();
            extract_cr2_embedded_preview(bytes)
                .wrap_err("Failed to extract embedded CR2 preview")?
        };
        let decoded = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("decode_cr2_embedded_jpeg").entered();
            image::load_from_memory(preview.jpeg_bytes)
                .wrap_err("Failed to decode embedded CR2 JPEG preview")?
        };
        return Ok(apply_cr2_orientation(decoded, preview.orientation));
    }

    let primary_decode = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("decode_image_primary").entered();
        image::load_from_memory(bytes)
    };

    match primary_decode {
        Ok(decoded) => Ok(decoded),
        Err(primary_error)
            if file_name.rsplit_once('.').is_some_and(|(_, extension)| {
                extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg")
            }) =>
        {
            decode_jpeg_with_zune(bytes).wrap_err_with(|| {
                format!(
                    "Failed to decode preview image with the primary JPEG decoder ({primary_error})"
                )
            })
        }
        Err(primary_error) => Err(primary_error).wrap_err("Failed to decode preview image"),
    }
}

fn apply_cr2_orientation(
    image: image::DynamicImage,
    orientation: Cr2Orientation,
) -> image::DynamicImage {
    match orientation {
        Cr2Orientation::Horizontal => image,
        Cr2Orientation::Rotate90 => image.rotate90(),
        Cr2Orientation::Rotate180 => image.rotate180(),
        Cr2Orientation::Rotate270 => image.rotate270(),
    }
}

fn decode_jpeg_with_zune(bytes: &[u8]) -> eyre::Result<DynamicImage> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("decode_jpeg_with_zune").entered();

    let options = DecoderOptions::new_cmd().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    let rgba_pixels = decoder
        .decode()
        .map_err(|error| eyre::eyre!(error.to_string()))?;
    let info = decoder
        .info()
        .ok_or_else(|| eyre::eyre!("JPEG fallback decoder returned no image info"))?;
    let image = RgbaImage::from_raw(u32::from(info.width), u32::from(info.height), rgba_pixels)
        .ok_or_else(|| eyre::eyre!("JPEG fallback decoder returned a malformed RGBA buffer"))?;
    Ok(DynamicImage::ImageRgba8(image))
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

    #[test]
    fn previewable_image_names_include_tiff_extensions() {
        assert!(super::is_previewable_image_name("IMG0003.tif"));
        assert!(super::is_previewable_image_name("IMG0003.TIFF"));
    }
}
