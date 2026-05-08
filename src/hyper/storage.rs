use eyre::Context;
use eyre::Result;
use eyre::bail;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
#[cfg(feature = "tracy")]
use tracing::debug;
#[cfg(feature = "tracy")]
use tracing::debug_span;

const FULL_FILE_CACHE_MAX_BYTES: u64 = 100 * 1024 * 1024;
#[cfg(feature = "tracy")]
const CACHE_HIT_CALLER_REPORT_THRESHOLD: u64 = 3;

#[derive(Debug, Clone)]
pub struct BackupStorage {
    inner: Arc<BackupStorageInner>,
}

#[derive(Debug)]
struct BackupStorageInner {
    backup_root: PathBuf,
    state: Mutex<BackupStorageState>,
}

#[derive(Debug, Default)]
struct BackupStorageState {
    metadata_by_path: HashMap<PathBuf, StorageMetadata>,
    full_file_cache: HashMap<PathBuf, Arc<Vec<u8>>>,
    sqlite_vfs_names_by_path: HashMap<PathBuf, String>,
    next_sqlite_vfs_id: u64,
    metrics: StorageMetrics,
}

#[derive(Debug, Clone, Default)]
struct StorageMetrics {
    total_read_calls: u64,
    total_cache_hits: u64,
    total_bytes_served: u64,
    total_filesystem_bytes_loaded: u64,
    by_path: HashMap<PathBuf, StoragePathMetrics>,
}

#[derive(Debug, Clone, Default)]
struct StoragePathMetrics {
    read_calls: u64,
    cache_hits: u64,
    bytes_served: u64,
    filesystem_bytes_loaded: u64,
    #[cfg(feature = "tracy")]
    cache_hit_callers: HashMap<String, u64>,
    #[cfg(feature = "tracy")]
    cache_hit_report_emitted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupStorageMetricsSnapshot {
    pub total_read_calls: u64,
    pub total_cache_hits: u64,
    pub total_bytes_served: u64,
    pub total_filesystem_bytes_loaded: u64,
    pub cached_file_count: usize,
    pub files: Vec<StoragePathMetricsSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoragePathMetricsSnapshot {
    pub path: PathBuf,
    pub read_calls: u64,
    pub cache_hits: u64,
    pub bytes_served: u64,
    pub filesystem_bytes_loaded: u64,
}

#[cfg(feature = "tracy")]
#[derive(Debug, Clone)]
struct CacheHitCallerReport {
    path: PathBuf,
    cache_hits: u64,
    callers: Vec<(String, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageMetadata {
    len: u64,
    is_file: bool,
    is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageDirectoryEntry {
    path: PathBuf,
    file_name: String,
    metadata: StorageMetadata,
}

impl BackupStorage {
    /// # Errors
    ///
    /// This function will return an error if the backup root cannot be
    /// canonicalized or is not a directory.
    pub fn open(backup_root: &Path) -> Result<Self> {
        let canonical_root = dunce::canonicalize(backup_root)
            .wrap_err_with(|| format!("Failed to canonicalize {}", backup_root.display()))?;
        let metadata = std::fs::metadata(&canonical_root)
            .wrap_err_with(|| format!("Failed to stat {}", canonical_root.display()))?;
        if !metadata.is_dir() {
            bail!(
                "Expected backup root to be a directory at {}",
                canonical_root.display()
            );
        }

        let mut metadata_by_path = HashMap::new();
        metadata_by_path.insert(
            canonical_root.clone(),
            StorageMetadata {
                len: metadata.len(),
                is_file: metadata.is_file(),
                is_dir: metadata.is_dir(),
            },
        );

        Ok(Self {
            inner: Arc::new(BackupStorageInner {
                backup_root: canonical_root,
                state: Mutex::new(BackupStorageState {
                    metadata_by_path,
                    full_file_cache: HashMap::new(),
                    sqlite_vfs_names_by_path: HashMap::new(),
                    next_sqlite_vfs_id: 0,
                    metrics: StorageMetrics::default(),
                }),
            }),
        })
    }

    #[must_use]
    pub fn backup_root(&self) -> &Path {
        &self.inner.backup_root
    }

    /// # Errors
    ///
    /// This function will return an error if the path is not within the backup
    /// root.
    pub fn ensure_within_backup_root(&self, path: &Path) -> Result<()> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_ensure_within_backup_root", path = %path.display())
            .entered();

        if path.starts_with(self.backup_root()) {
            return Ok(());
        }

        bail!(
            "Path {} is outside backup root {}",
            path.display(),
            self.backup_root().display()
        )
    }

    /// # Errors
    ///
    /// This function will return an error if the path cannot be stated.
    pub fn metadata(&self, path: &Path) -> Result<StorageMetadata> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_metadata", path = %path.display()).entered();

        self.ensure_within_backup_root(path)?;
        if let Some(metadata) = lock_or_recover(&self.inner.state)
            .metadata_by_path
            .get(path)
            .cloned()
        {
            return Ok(metadata);
        }

        let metadata = std::fs::metadata(path)
            .wrap_err_with(|| format!("Failed to stat {}", path.display()))?;
        let snapshot = StorageMetadata {
            len: metadata.len(),
            is_file: metadata.is_file(),
            is_dir: metadata.is_dir(),
        };
        lock_or_recover(&self.inner.state)
            .metadata_by_path
            .insert(path.to_path_buf(), snapshot.clone());
        Ok(snapshot)
    }

    /// # Errors
    ///
    /// This function will return an error if the path is outside the backup
    /// root or if metadata lookup fails for a reason other than the path not
    /// existing.
    pub fn try_metadata(&self, path: &Path) -> Result<Option<StorageMetadata>> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_try_metadata", path = %path.display()).entered();

        self.ensure_within_backup_root(path)?;
        match self.metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error) => {
                if let Some(io_error) = error.downcast_ref::<std::io::Error>()
                    && io_error.kind() == std::io::ErrorKind::NotFound
                {
                    return Ok(None);
                }
                Err(error)
            }
        }
    }

    /// # Errors
    ///
    /// This function will return an error if the path cannot be tested.
    pub fn is_file(&self, path: &Path) -> Result<bool> {
        Ok(self.metadata(path)?.is_file())
    }

    /// # Errors
    ///
    /// This function will return an error if the path cannot be tested.
    pub fn is_dir(&self, path: &Path) -> Result<bool> {
        Ok(self.metadata(path)?.is_dir())
    }

    /// # Errors
    ///
    /// This function will return an error if the directory cannot be
    /// enumerated.
    pub fn read_dir(&self, path: &Path) -> Result<Vec<StorageDirectoryEntry>> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_read_dir", path = %path.display()).entered();

        self.ensure_within_backup_root(path)?;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)
            .wrap_err_with(|| format!("Failed to enumerate {}", path.display()))?
        {
            let entry =
                entry.wrap_err_with(|| format!("Failed to read entry in {}", path.display()))?;
            let entry_path = entry.path();
            self.ensure_within_backup_root(&entry_path)?;
            let metadata = entry
                .metadata()
                .wrap_err_with(|| format!("Failed to stat {}", entry_path.display()))?;
            let snapshot = StorageMetadata {
                len: metadata.len(),
                is_file: metadata.is_file(),
                is_dir: metadata.is_dir(),
            };
            lock_or_recover(&self.inner.state)
                .metadata_by_path
                .insert(entry_path.clone(), snapshot.clone());

            let Some(file_name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            entries.push(StorageDirectoryEntry {
                path: entry_path,
                file_name,
                metadata: snapshot,
            });
        }
        Ok(entries)
    }

    /// # Errors
    ///
    /// This function will return an error if the file cannot be read.
    #[track_caller]
    pub fn read_all(&self, path: &Path) -> Result<Vec<u8>> {
        let caller = Location::caller();

        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "backup_storage_read_all",
            path = %path.display(),
            caller = %caller_display(caller)
        )
        .entered();

        self.ensure_within_backup_root(path)?;

        let cached_bytes = {
            lock_or_recover(&self.inner.state)
                .full_file_cache
                .get(path)
                .cloned()
        };
        if let Some(bytes) = cached_bytes {
            self.record_read_metrics(path, u64::try_from(bytes.len())?, true, 0, caller);
            return Ok((*bytes).clone());
        }

        let bytes = self.load_full_file(path)?;
        self.record_read_metrics(
            path,
            u64::try_from(bytes.len())?,
            false,
            u64::try_from(bytes.len())?,
            caller,
        );
        Ok(bytes)
    }

    /// # Errors
    ///
    /// This function will return an error if the file cannot be read.
    #[track_caller]
    pub fn read_range(&self, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
        let caller = Location::caller();

        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "backup_storage_read_range",
            path = %path.display(),
            offset,
            len,
            caller = %caller_display(caller)
        )
        .entered();

        self.ensure_within_backup_root(path)?;
        let metadata = self.metadata(path)?;
        if !metadata.is_file() {
            bail!("Expected {} to be a file", path.display());
        }

        let cached_bytes = {
            lock_or_recover(&self.inner.state)
                .full_file_cache
                .get(path)
                .cloned()
        };
        if let Some(bytes) = cached_bytes {
            let range = read_range_from_slice(path, bytes.as_slice(), offset, len)?;
            self.record_read_metrics(path, u64::try_from(range.len())?, true, 0, caller);
            return Ok(range);
        }

        if metadata.len() <= FULL_FILE_CACHE_MAX_BYTES {
            let bytes = self.load_full_file(path)?;
            let range = read_range_from_slice(path, &bytes, offset, len)?;
            self.record_read_metrics(
                path,
                u64::try_from(range.len())?,
                false,
                metadata.len(),
                caller,
            );
            return Ok(range);
        }

        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "backup_storage_read_large_file_range",
            path = %path.display(),
            offset,
            len
        )
        .entered();

        let mut file =
            File::open(path).wrap_err_with(|| format!("Failed to open {}", path.display()))?;
        file.seek(SeekFrom::Start(offset))
            .wrap_err_with(|| format!("Failed to seek to {offset} in {}", path.display()))?;

        let mut bytes = vec![0_u8; len];
        file.read_exact(&mut bytes).wrap_err_with(|| {
            format!(
                "Failed to read {len} bytes from {} at offset {offset}",
                path.display()
            )
        })?;
        self.record_read_metrics(
            path,
            u64::try_from(bytes.len())?,
            false,
            u64::try_from(bytes.len())?,
            caller,
        );
        Ok(bytes)
    }

    /// # Errors
    ///
    /// This function will return an error if the file cannot be read as UTF-8
    /// text.
    #[track_caller]
    pub fn read_to_string(&self, path: &Path) -> Result<String> {
        #[cfg(feature = "tracy")]
        let caller = Location::caller();

        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "backup_storage_read_to_string",
            path = %path.display(),
            caller = %caller_display(caller)
        )
        .entered();

        let bytes = self.read_all(path)?;
        String::from_utf8(bytes)
            .wrap_err_with(|| format!("Failed to decode {} as UTF-8", path.display()))
    }

    /// # Errors
    ///
    /// This function will return an error if the path is outside the backup
    /// root.
    pub fn sqlite_vfs_name_for(&self, path: &Path) -> Result<(String, bool)> {
        #[cfg(feature = "tracy")]
        let _span =
            debug_span!("backup_storage_sqlite_vfs_name_for", path = %path.display()).entered();

        self.ensure_within_backup_root(path)?;

        let mut state = lock_or_recover(&self.inner.state);
        if let Some(name) = state.sqlite_vfs_names_by_path.get(path).cloned() {
            return Ok((name, false));
        }

        let name = format!("teamy_hbe_backup_{:016x}", state.next_sqlite_vfs_id);
        state.next_sqlite_vfs_id += 1;
        state
            .sqlite_vfs_names_by_path
            .insert(path.to_path_buf(), name.clone());
        Ok((name, true))
    }

    #[must_use]
    pub fn metrics_snapshot(&self) -> BackupStorageMetricsSnapshot {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_metrics_snapshot").entered();

        let state = lock_or_recover(&self.inner.state);
        let mut files = state
            .metrics
            .by_path
            .iter()
            .map(|(path, metrics)| StoragePathMetricsSnapshot {
                path: path.clone(),
                read_calls: metrics.read_calls,
                cache_hits: metrics.cache_hits,
                bytes_served: metrics.bytes_served,
                filesystem_bytes_loaded: metrics.filesystem_bytes_loaded,
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| {
            right
                .cache_hits
                .cmp(&left.cache_hits)
                .then_with(|| right.read_calls.cmp(&left.read_calls))
                .then_with(|| left.path.cmp(&right.path))
        });

        BackupStorageMetricsSnapshot {
            total_read_calls: state.metrics.total_read_calls,
            total_cache_hits: state.metrics.total_cache_hits,
            total_bytes_served: state.metrics.total_bytes_served,
            total_filesystem_bytes_loaded: state.metrics.total_filesystem_bytes_loaded,
            cached_file_count: state.full_file_cache.len(),
            files,
        }
    }

    fn load_full_file(&self, path: &Path) -> Result<Vec<u8>> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("backup_storage_load_full_file", path = %path.display()).entered();

        let metadata = self.metadata(path)?;
        if !metadata.is_file() {
            bail!("Expected {} to be a file", path.display());
        }

        let bytes =
            std::fs::read(path).wrap_err_with(|| format!("Failed to read {}", path.display()))?;
        if metadata.len() <= FULL_FILE_CACHE_MAX_BYTES {
            lock_or_recover(&self.inner.state)
                .full_file_cache
                .insert(path.to_path_buf(), Arc::new(bytes.clone()));
        }
        Ok(bytes)
    }

    fn record_read_metrics(
        &self,
        path: &Path,
        bytes_served: u64,
        cache_hit: bool,
        filesystem_bytes_loaded: u64,
        caller: &'static Location<'static>,
    ) {
        #[cfg(not(feature = "tracy"))]
        let _ = caller;

        #[cfg(feature = "tracy")]
        let report = {
            let mut state = lock_or_recover(&self.inner.state);
            state.metrics.total_read_calls += 1;
            state.metrics.total_bytes_served += bytes_served;
            state.metrics.total_filesystem_bytes_loaded += filesystem_bytes_loaded;
            if cache_hit {
                state.metrics.total_cache_hits += 1;
            }

            let path_metrics = state.metrics.by_path.entry(path.to_path_buf()).or_default();
            path_metrics.read_calls += 1;
            path_metrics.bytes_served += bytes_served;
            path_metrics.filesystem_bytes_loaded += filesystem_bytes_loaded;

            if cache_hit {
                path_metrics.cache_hits += 1;
                update_cache_hit_callers(path, path_metrics, caller)
            } else {
                None
            }
        };

        #[cfg(not(feature = "tracy"))]
        {
            let mut state = lock_or_recover(&self.inner.state);
            state.metrics.total_read_calls += 1;
            state.metrics.total_bytes_served += bytes_served;
            state.metrics.total_filesystem_bytes_loaded += filesystem_bytes_loaded;
            if cache_hit {
                state.metrics.total_cache_hits += 1;
            }

            let path_metrics = state.metrics.by_path.entry(path.to_path_buf()).or_default();
            path_metrics.read_calls += 1;
            path_metrics.bytes_served += bytes_served;
            path_metrics.filesystem_bytes_loaded += filesystem_bytes_loaded;
            if cache_hit {
                path_metrics.cache_hits += 1;
            }
        }

        #[cfg(feature = "tracy")]
        if let Some(report) = report {
            debug!(
                path = %report.path.display(),
                cache_hits = report.cache_hits,
                callers = %format_cache_hit_caller_report(&report.callers),
                "Storage file cache hit threshold reached"
            );
        }
    }
}

impl StorageMetadata {
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn is_file(&self) -> bool {
        self.is_file
    }

    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }
}

impl StorageDirectoryEntry {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    #[must_use]
    pub fn metadata(&self) -> &StorageMetadata {
        &self.metadata
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(feature = "tracy")]
fn caller_display(caller: &'static Location<'static>) -> String {
    format!("{}:{}:{}", caller.file(), caller.line(), caller.column())
}

#[cfg(feature = "tracy")]
fn update_cache_hit_callers(
    path: &Path,
    metrics: &mut StoragePathMetrics,
    caller: &'static Location<'static>,
) -> Option<CacheHitCallerReport> {
    let caller = caller_display(caller);
    *metrics.cache_hit_callers.entry(caller).or_insert(0) += 1;

    if metrics.cache_hits < CACHE_HIT_CALLER_REPORT_THRESHOLD || metrics.cache_hit_report_emitted {
        return None;
    }

    metrics.cache_hit_report_emitted = true;
    let mut callers = metrics
        .cache_hit_callers
        .iter()
        .map(|(caller, count)| (caller.clone(), *count))
        .collect::<Vec<_>>();
    callers.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));

    Some(CacheHitCallerReport {
        path: path.to_path_buf(),
        cache_hits: metrics.cache_hits,
        callers,
    })
}

#[cfg(feature = "tracy")]
fn format_cache_hit_caller_report(callers: &[(String, u64)]) -> String {
    callers
        .iter()
        .map(|(caller, count)| format!("{caller} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_range_from_slice(path: &Path, bytes: &[u8], offset: u64, len: usize) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span =
        debug_span!("backup_storage_read_range_from_slice", path = %path.display(), offset, len)
            .entered();

    let start = usize::try_from(offset)?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| eyre::eyre!("Range overflow while reading {}", path.display()))?;
    let Some(slice) = bytes.get(start..end) else {
        bail!(
            "Failed to read {len} bytes from {} at offset {offset}: range exceeds file size",
            path.display()
        );
    };
    Ok(slice.to_vec())
}

#[cfg(test)]
mod tests {
    use super::BackupStorage;

    #[test]
    fn records_cache_hits_for_repeat_whole_and_range_reads() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let path = temp_dir.path().join("sample.bin");
        std::fs::write(&path, b"hello").expect("sample file should write");

        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let first = storage.read_all(&path).expect("first read should succeed");
        let second = storage
            .read_all(&path)
            .expect("second read should hit cache");
        let range = storage
            .read_range(&path, 1, 3)
            .expect("range read should hit cached bytes");

        assert_eq!(first, b"hello");
        assert_eq!(second, b"hello");
        assert_eq!(range, b"ell");

        let metrics = storage.metrics_snapshot();
        assert_eq!(metrics.total_read_calls, 3);
        assert_eq!(metrics.total_cache_hits, 2);
        assert_eq!(metrics.total_bytes_served, 13);
        assert_eq!(metrics.total_filesystem_bytes_loaded, 5);
        assert_eq!(metrics.cached_file_count, 1);
        assert_eq!(metrics.files.len(), 1);
        assert_eq!(metrics.files[0].path, path);
        assert_eq!(metrics.files[0].read_calls, 3);
        assert_eq!(metrics.files[0].cache_hits, 2);
        assert_eq!(metrics.files[0].bytes_served, 13);
        assert_eq!(metrics.files[0].filesystem_bytes_loaded, 5);
    }
}
