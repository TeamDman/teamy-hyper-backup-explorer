use crate::hyper::metadata::BackupVersion;
use crate::hyper::metadata::GuardConfigSnapshot;
use crate::hyper::metadata::read_backup_version;
use crate::hyper::metadata::read_guard_config;
use crate::hyper::sqlite::FileInfoDatabaseSummary;
use crate::hyper::sqlite::ShareDirectoryEntryRow;
use crate::hyper::sqlite::ShareDirectoryQueryCache;
use crate::hyper::sqlite::summarize_file_info_db;
use crate::hyper::storage::BackupStorage;
use crate::hyper::vfs::DirectoryEntry;
use crate::hyper::vfs::VirtualPath;
use crate::hyper::vfs::resolve_entry;
use eyre::Context;
use eyre::Result;
use eyre::bail;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info_span;

#[derive(Debug, Clone)]
pub struct BackupArchive {
    bkpi_path: PathBuf,
    backup_root: PathBuf,
    storage: Arc<BackupStorage>,
    share_root_dir: PathBuf,
    index_ver_path: PathBuf,
    target_ver_path: PathBuf,
    guard_config_path: PathBuf,
    local_bucket_db_path: PathBuf,
    local_file_db_path: PathBuf,
    virtual_file_index_dir: PathBuf,
    file_chunk_index_dirs: Vec<PathBuf>,
    share_directory_cache: ShareDirectoryQueryCache,
}

impl PartialEq for BackupArchive {
    fn eq(&self, other: &Self) -> bool {
        self.bkpi_path == other.bkpi_path
            && self.backup_root == other.backup_root
            && self.share_root_dir == other.share_root_dir
            && self.index_ver_path == other.index_ver_path
            && self.target_ver_path == other.target_ver_path
            && self.guard_config_path == other.guard_config_path
            && self.local_bucket_db_path == other.local_bucket_db_path
            && self.local_file_db_path == other.local_file_db_path
            && self.virtual_file_index_dir == other.virtual_file_index_dir
            && self.file_chunk_index_dirs == other.file_chunk_index_dirs
    }
}

impl Eq for BackupArchive {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupStatus {
    pub bkpi_path: PathBuf,
    pub backup_root: PathBuf,
    pub index_version: BackupVersion,
    pub target_version: BackupVersion,
    pub guard_config: GuardConfigSnapshot,
    pub local_bucket_db: FileInfoDatabaseSummary,
    pub local_file_db: FileInfoDatabaseSummary,
    pub virtual_file_index: IndexDirectoryStatus,
    pub file_chunk_indexes: Vec<IndexDirectoryStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDirectoryStatus {
    pub name: String,
    pub path: PathBuf,
    pub shard_count: u64,
    pub total_size_bytes: u64,
}

impl BackupArchive {
    /// # Errors
    ///
    /// This function will return an error if the `.bkpi` file is invalid or if
    /// the expected backup structure is missing.
    pub fn open<P: AsRef<Path>>(bkpi_path: P) -> Result<Self> {
        let bkpi_path = bkpi_path.as_ref().to_path_buf();
        let _span = info_span!("open_backup_archive", path = %bkpi_path.display()).entered();

        if !bkpi_path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("bkpi"))
        {
            bail!("Expected a .bkpi file, got {}", bkpi_path.display());
        }

        let Some(backup_root) = bkpi_path.parent().map(Path::to_path_buf) else {
            bail!(
                "Backup path {} has no parent directory",
                bkpi_path.display()
            );
        };

        let storage = Arc::new(BackupStorage::open(&backup_root)?);
        let backup_root = storage.backup_root().to_path_buf();

        ensure_file(storage.as_ref(), &bkpi_path, "bkpi entrypoint")?;

        let config_dir = backup_root.join("Config");
        let guard_dir = backup_root.join("Guard");
        let share_root_dir = config_dir.join("@Share");
        ensure_dir(storage.as_ref(), &config_dir, "Config directory")?;
        ensure_dir(storage.as_ref(), &guard_dir, "Guard directory")?;
        ensure_dir(storage.as_ref(), &share_root_dir, "Config/@Share directory")?;

        let index_ver_path = config_dir.join("index_ver.json");
        let target_ver_path = config_dir.join("target_ver.json");
        let guard_config_path = guard_dir.join("config.json");
        let local_bucket_db_path = guard_dir.join("local_bucket.db");
        let local_file_db_path = guard_dir.join("local_file.db");
        let virtual_file_index_dir = config_dir.join("virtual_file.index");

        ensure_file(storage.as_ref(), &index_ver_path, "Config/index_ver.json")?;
        ensure_file(storage.as_ref(), &target_ver_path, "Config/target_ver.json")?;
        ensure_file(storage.as_ref(), &guard_config_path, "Guard/config.json")?;
        ensure_file(
            storage.as_ref(),
            &local_bucket_db_path,
            "Guard/local_bucket.db",
        )?;
        ensure_file(storage.as_ref(), &local_file_db_path, "Guard/local_file.db")?;
        ensure_dir(
            storage.as_ref(),
            &virtual_file_index_dir,
            "Config/virtual_file.index",
        )?;

        let mut file_chunk_index_dirs = storage
            .read_dir(&config_dir)?
            .into_iter()
            .filter(|entry| {
                entry.metadata().is_dir()
                    && Path::new(entry.file_name())
                        .extension()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("index"))
                    && Path::new(entry.file_name())
                        .file_stem()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|stem| stem.starts_with("file_chunk"))
            })
            .map(|entry| entry.path().to_path_buf())
            .collect::<Vec<_>>();
        file_chunk_index_dirs.sort();

        if file_chunk_index_dirs.is_empty() {
            bail!(
                "Backup root {} does not contain any Config/file_chunk*.index directories",
                backup_root.display()
            );
        }

        Ok(Self {
            bkpi_path,
            backup_root,
            storage,
            share_root_dir,
            index_ver_path,
            target_ver_path,
            guard_config_path,
            local_bucket_db_path,
            local_file_db_path,
            virtual_file_index_dir,
            file_chunk_index_dirs,
            share_directory_cache: ShareDirectoryQueryCache::default(),
        })
    }

    #[must_use]
    pub fn bkpi_path(&self) -> &Path {
        &self.bkpi_path
    }

    #[must_use]
    pub fn backup_root(&self) -> &Path {
        &self.backup_root
    }

    #[must_use]
    pub(crate) fn storage(&self) -> &BackupStorage {
        self.storage.as_ref()
    }

    #[must_use]
    pub fn share_root_dir(&self) -> &Path {
        &self.share_root_dir
    }

    pub(crate) fn virtual_file_index_dir_path(&self) -> &Path {
        &self.virtual_file_index_dir
    }

    pub(crate) fn file_chunk_index_dir_for_id(&self, file_chunk_index_id: u16) -> Result<&Path> {
        self.file_chunk_index_dirs
            .iter()
            .find(|path| {
                path.file_stem()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|stem| stem.strip_prefix("file_chunk"))
                    .and_then(|suffix| suffix.parse::<u16>().ok())
                    == Some(file_chunk_index_id)
            })
            .map(PathBuf::as_path)
            .ok_or_else(|| {
                eyre::eyre!("Missing Config/file_chunk{file_chunk_index_id}.index directory")
            })
    }

    /// # Errors
    ///
    /// This function will return an error if the share database cannot be
    /// opened or if its directory rows cannot be queried.
    pub(crate) fn list_share_directory_rows(
        &self,
        path: &Path,
        parent_name_id: &[u8],
    ) -> Result<Vec<ShareDirectoryEntryRow>> {
        self.share_directory_cache
            .list_rows(self.storage(), path, parent_name_id)
    }

    #[must_use]
    pub(crate) fn chunk_index_dir(&self) -> PathBuf {
        self.backup_root.join("Pool").join("chunk_index")
    }

    #[must_use]
    pub(crate) fn bucket_data_dir(&self) -> PathBuf {
        self.backup_root.join("Pool").join("0")
    }

    #[must_use]
    pub(crate) fn candidate_chunk_db_path(&self) -> PathBuf {
        let config_dir = self.backup_root.join("Config");
        let duplicate_path = config_dir.join("candidate_chunk.db_dup");

        // Prefer the duplicate snapshot when it is present. The primary
        // candidate DB can be WAL-backed, and validation/extraction must never
        // rely on SQLite mutating or coordinating sidecar state inside the
        // backup directory.
        match self.storage.try_metadata(&duplicate_path) {
            Ok(Some(metadata)) if metadata.is_file() => duplicate_path,
            _ => config_dir.join("candidate_chunk.db"),
        }
    }

    /// # Errors
    ///
    /// This function will return an error if any required metadata file cannot
    /// be read or parsed.
    pub fn status(&self) -> Result<BackupStatus> {
        let file_chunk_indexes = self
            .file_chunk_index_dirs
            .iter()
            .map(|path| summarize_index_directory(self.storage(), path))
            .collect::<Result<Vec<_>>>()?;

        Ok(BackupStatus {
            bkpi_path: self.bkpi_path.clone(),
            backup_root: self.backup_root.clone(),
            index_version: read_backup_version(self.storage(), &self.index_ver_path)?,
            target_version: read_backup_version(self.storage(), &self.target_ver_path)?,
            guard_config: read_guard_config(self.storage(), &self.guard_config_path)?,
            local_bucket_db: summarize_file_info_db(self.storage(), &self.local_bucket_db_path)?,
            local_file_db: summarize_file_info_db(self.storage(), &self.local_file_db_path)?,
            virtual_file_index: summarize_index_directory(
                self.storage(),
                &self.virtual_file_index_dir,
            )?,
            file_chunk_indexes,
        })
    }

    /// # Errors
    ///
    /// This function will return an error if the requested virtual directory
    /// cannot be resolved from the backup metadata databases.
    pub fn list_directory(&self, path: &VirtualPath) -> Result<Vec<DirectoryEntry>> {
        crate::hyper::vfs::list_directory(self, path)
    }

    /// # Errors
    ///
    /// This function will return an error if the provided directory entry does
    /// not identify a directory or if its children cannot be queried from the
    /// backup metadata databases.
    pub fn list_directory_from_entry(
        &self,
        path: &VirtualPath,
        entry: &DirectoryEntry,
    ) -> Result<Vec<DirectoryEntry>> {
        crate::hyper::vfs::list_directory_from_entry(self, path, entry)
    }

    /// # Errors
    ///
    /// This function will return an error if the virtual path does not resolve
    /// to a concrete backup entry.
    pub fn resolve_entry(&self, path: &VirtualPath) -> Result<DirectoryEntry> {
        resolve_entry(self, path)
    }

    /// # Errors
    ///
    /// This function will return an error if the source file cannot be
    /// resolved or if extraction fails.
    pub fn copy_virtual_file<P: AsRef<Path>>(
        &self,
        source: &VirtualPath,
        destination: P,
    ) -> Result<PathBuf> {
        crate::hyper::extract::copy_virtual_file(self, source, destination.as_ref())
    }

    /// # Errors
    ///
    /// This function will return an error if the source file cannot be
    /// resolved or if extraction into memory fails.
    pub fn read_virtual_file_bytes(&self, source: &VirtualPath) -> Result<Vec<u8>> {
        crate::hyper::extract::read_virtual_file_bytes(self, source)
    }

    /// # Errors
    ///
    /// This function will return an error if the source file cannot be
    /// resolved, extraction fails, or the operation is cancelled.
    pub fn read_virtual_file_bytes_cancellable(
        &self,
        source: &VirtualPath,
        should_cancel: impl FnMut() -> bool,
    ) -> Result<Vec<u8>> {
        crate::hyper::extract::read_virtual_file_bytes_cancellable(self, source, should_cancel)
    }

    /// # Errors
    ///
    /// This function will return an error if the provided source entry is not
    /// a file, extraction fails, or the operation is cancelled.
    pub fn read_virtual_file_bytes_from_entry_cancellable(
        &self,
        source: &VirtualPath,
        entry: &DirectoryEntry,
        should_cancel: impl FnMut() -> bool,
    ) -> Result<Vec<u8>> {
        crate::hyper::extract::read_virtual_file_bytes_from_entry_cancellable(
            self,
            source,
            entry,
            should_cancel,
        )
    }
}

impl BackupStatus {
    #[must_use]
    pub fn render(&self) -> String {
        let mut lines = vec![
            format!("backup root: {}", self.backup_root.display()),
            format!("bkpi path: {}", self.bkpi_path.display()),
            format!("index version: {}", self.index_version),
            format!("target version: {}", self.target_version),
            format!(
                "guard state: {}",
                self.guard_config.state.as_deref().unwrap_or("<unknown>")
            ),
        ];

        if let Some(version) = self.guard_config.version {
            lines.push(format!("guard version: {version}"));
        }

        if let Some(last_write_begin) = self.guard_config.last_write_begin {
            lines.push(format!("guard last_write_begin: {last_write_begin}"));
        }

        lines.push(format_database_summary(
            "local_bucket.db",
            &self.local_bucket_db,
        ));
        lines.push(format_database_summary(
            "local_file.db",
            &self.local_file_db,
        ));
        lines.push(format_index_summary(&self.virtual_file_index));
        lines.push("file_chunk indexes:".to_string());

        for index in &self.file_chunk_indexes {
            lines.push(format!(
                "  {}: shards={}, total-bytes={}",
                index.name, index.shard_count, index.total_size_bytes
            ));
        }

        lines.join("\n")
    }
}

fn ensure_file(storage: &BackupStorage, path: &Path, label: &str) -> Result<()> {
    let metadata = storage
        .metadata(path)
        .wrap_err_with(|| format!("Failed to stat {} at {}", label, path.display()))?;
    if !metadata.is_file() {
        bail!("Expected {} to be a file at {}", label, path.display());
    }
    Ok(())
}

fn ensure_dir(storage: &BackupStorage, path: &Path, label: &str) -> Result<()> {
    let metadata = storage
        .metadata(path)
        .wrap_err_with(|| format!("Failed to stat {} at {}", label, path.display()))?;
    if !metadata.is_dir() {
        bail!("Expected {} to be a directory at {}", label, path.display());
    }
    Ok(())
}

fn summarize_index_directory(storage: &BackupStorage, path: &Path) -> Result<IndexDirectoryStatus> {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map_or_else(|| path.display().to_string(), ToOwned::to_owned);

    let mut shard_count = 0_u64;
    let mut total_size_bytes = 0_u64;

    for entry in storage.read_dir(path)? {
        let metadata = entry.metadata();
        if metadata.is_file() {
            shard_count += 1;
            total_size_bytes += metadata.len();
        }
    }

    Ok(IndexDirectoryStatus {
        name,
        path: path.to_path_buf(),
        shard_count,
        total_size_bytes,
    })
}

fn format_database_summary(label: &str, summary: &FileInfoDatabaseSummary) -> String {
    format!(
        "{label}: file-bytes={}, rows={}, named-rows={}, distinct-types={}, declared-bytes={}",
        summary.file_size_bytes,
        summary.row_count,
        summary.named_row_count,
        summary.distinct_type_count,
        summary.declared_size_bytes,
    )
}

fn format_index_summary(summary: &IndexDirectoryStatus) -> String {
    format!(
        "{}: shards={}, total-bytes={}",
        summary.name, summary.shard_count, summary.total_size_bytes
    )
}
