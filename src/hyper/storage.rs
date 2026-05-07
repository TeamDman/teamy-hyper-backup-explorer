use eyre::Context;
use eyre::Result;
use eyre::bail;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

const FULL_FILE_CACHE_MAX_BYTES: u64 = 100 * 1024 * 1024;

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
            bail!("Expected backup root to be a directory at {}", canonical_root.display());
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

    pub fn try_metadata(&self, path: &Path) -> Result<Option<StorageMetadata>> {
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
        self.ensure_within_backup_root(path)?;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)
            .wrap_err_with(|| format!("Failed to enumerate {}", path.display()))?
        {
            let entry = entry.wrap_err_with(|| format!("Failed to read entry in {}", path.display()))?;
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
    pub fn read_all(&self, path: &Path) -> Result<Vec<u8>> {
        self.ensure_within_backup_root(path)?;

        if let Some(bytes) = lock_or_recover(&self.inner.state)
            .full_file_cache
            .get(path)
            .cloned()
        {
            return Ok((*bytes).clone());
        }

        let metadata = self.metadata(path)?;
        if !metadata.is_file() {
            bail!("Expected {} to be a file", path.display());
        }

        let bytes = std::fs::read(path)
            .wrap_err_with(|| format!("Failed to read {}", path.display()))?;
        if metadata.len() <= FULL_FILE_CACHE_MAX_BYTES {
            lock_or_recover(&self.inner.state)
                .full_file_cache
                .insert(path.to_path_buf(), Arc::new(bytes.clone()));
        }
        Ok(bytes)
    }

    /// # Errors
    ///
    /// This function will return an error if the file cannot be read.
    pub fn read_range(&self, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.ensure_within_backup_root(path)?;
        let metadata = self.metadata(path)?;
        if !metadata.is_file() {
            bail!("Expected {} to be a file", path.display());
        }

        if let Some(bytes) = lock_or_recover(&self.inner.state)
            .full_file_cache
            .get(path)
            .cloned()
        {
            return read_range_from_slice(path, bytes.as_slice(), offset, len);
        }

        if metadata.len() <= FULL_FILE_CACHE_MAX_BYTES {
            let bytes = self.read_all(path)?;
            return read_range_from_slice(path, &bytes, offset, len);
        }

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
        Ok(bytes)
    }

    /// # Errors
    ///
    /// This function will return an error if the file cannot be read as UTF-8
    /// text.
    pub fn read_to_string(&self, path: &Path) -> Result<String> {
        let bytes = self.read_all(path)?;
        String::from_utf8(bytes)
            .wrap_err_with(|| format!("Failed to decode {} as UTF-8", path.display()))
    }

    /// # Errors
    ///
    /// This function will return an error if the path is outside the backup
    /// root.
    pub fn sqlite_vfs_name_for(&self, path: &Path) -> Result<(String, bool)> {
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
}

impl StorageMetadata {
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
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

fn read_range_from_slice(path: &Path, bytes: &[u8], offset: u64, len: usize) -> Result<Vec<u8>> {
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