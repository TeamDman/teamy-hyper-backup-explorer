use crate::hyper::storage::BackupStorage;
use eyre::Context;
use eyre::Result;
use eyre::bail;
use rusqlite::Connection;
use rusqlite::MAIN_DB;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::params;
use sqlite_vfs::DatabaseHandle;
use sqlite_vfs::LockKind;
use sqlite_vfs::OpenAccess;
use sqlite_vfs::OpenKind;
use sqlite_vfs::OpenOptions;
use sqlite_vfs::Vfs;
use sqlite_vfs::WalDisabled;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
#[cfg(feature = "tracy")]
use tracing::debug_span;

const CAND_FILE_HEADER_LEN: usize = 64;
const CAND_FILE_HEADER_MAGIC: [u8; 4] = [0x70, 0x53, 0xA8, 0x6E];
const SQLITE_IN_MEMORY_MAX_BYTES: u64 = 64 * 1024 * 1024;
const STORAGE_BACKED_SQLITE_DB_NAME: &str = "backup.db";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfoDatabaseSummary {
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub row_count: u64,
    pub named_row_count: u64,
    pub distinct_type_count: u64,
    pub declared_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareDirectoryEntryRow {
    pub name_id: Vec<u8>,
    pub file_name: String,
    pub mode: u32,
    pub size: u64,
    pub off_virtual_file: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateChunkRecord {
    pub md5: [u8; 16],
    pub flags: u32,
    pub logical_size: u32,
    pub chunk_ref: u64,
    pub next_logical_size: u32,
    pub crc32: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateChunkManifest {
    pub cand_id: i64,
    pub source: CandidateChunkManifestSource,
    pub records: Vec<CandidateChunkRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateChunkManifestSource {
    Direct,
    FileIndirection,
    CandFileSidecar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateChunkBlobKind {
    Manifest,
    FileIndirection { target_cand_id: i64 },
    Ignore,
}

#[derive(Debug, Clone, Default)]
pub struct ShareDirectoryQueryCache {
    latest_version_ids: Arc<Mutex<HashMap<PathBuf, u64>>>,
    rows_by_parent: Arc<Mutex<HashMap<ShareDirectoryCacheKey, Vec<ShareDirectoryEntryRow>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ShareDirectoryCacheKey {
    path: PathBuf,
    parent_name_id: Vec<u8>,
}

impl CandidateChunkManifest {
    #[must_use]
    pub fn total_logical_size(&self) -> u64 {
        self.records
            .iter()
            .map(|record| u64::from(record.logical_size))
            .sum()
    }
}

impl ShareDirectoryQueryCache {
    /// # Errors
    ///
    /// This function will return an error if the share database cannot be
    /// opened, if the latest version cannot be determined, or if the directory
    /// query fails.
    pub fn list_rows(
        &self,
        storage: &BackupStorage,
        path: &Path,
        parent_name_id: &[u8],
    ) -> Result<Vec<ShareDirectoryEntryRow>> {
        let key = ShareDirectoryCacheKey {
            path: path.to_path_buf(),
            parent_name_id: parent_name_id.to_vec(),
        };
        if let Some(rows) = lock_or_recover(&self.rows_by_parent).get(&key).cloned() {
            return Ok(rows);
        }

        let latest_version_id = if let Some(version_id) =
            lock_or_recover(&self.latest_version_ids).get(path).copied()
        {
            version_id
        } else {
            let version_id = query_share_latest_version_id(storage, path)?;
            lock_or_recover(&self.latest_version_ids).insert(path.to_path_buf(), version_id);
            version_id
        };

        let rows = query_share_directory_rows(storage, path, parent_name_id, latest_version_id)?;
        let mut cache = lock_or_recover(&self.rows_by_parent);
        Ok(cache.entry(key).or_insert_with(|| rows.clone()).clone())
    }
}

/// # Errors
///
/// This function will return an error if the database file cannot be opened
/// read-only or if the expected `file_info` table cannot be queried.
pub fn summarize_file_info_db(
    storage: &BackupStorage,
    path: &Path,
) -> Result<FileInfoDatabaseSummary> {
    let file_size_bytes = storage.metadata(path)?.len();
    let connection = open_backup_sqlite_connection(storage, path)?;

    Ok(FileInfoDatabaseSummary {
        path: path.to_path_buf(),
        file_size_bytes,
        row_count: query_u64(&connection, "SELECT COUNT(*) FROM file_info")?,
        named_row_count: query_u64(
            &connection,
            "SELECT COUNT(*) FROM file_info WHERE COALESCE(name, '') != ''",
        )?,
        distinct_type_count: query_u64(&connection, "SELECT COUNT(DISTINCT type) FROM file_info")?,
        declared_size_bytes: query_u64(
            &connection,
            "SELECT COALESCE(SUM(size), 0) FROM file_info",
        )?,
    })
}

/// # Errors
///
/// This function will return an error if the share database cannot be opened,
/// if the latest version cannot be determined, or if the directory query fails.
pub fn list_share_directory_rows(
    storage: &BackupStorage,
    path: &Path,
    parent_name_id: &[u8],
) -> Result<Vec<ShareDirectoryEntryRow>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("list_share_directory_rows").entered();

    let latest_version_id = query_share_latest_version_id(storage, path)?;
    query_share_directory_rows(storage, path, parent_name_id, latest_version_id)
}

fn query_share_latest_version_id(storage: &BackupStorage, path: &Path) -> Result<u64> {
    let connection = open_backup_sqlite_connection(storage, path)?;

    query_u64(
        &connection,
        "SELECT COALESCE(MAX(version_id), 0) FROM version_list",
    )
}

fn query_share_directory_rows(
    storage: &BackupStorage,
    path: &Path,
    parent_name_id: &[u8],
    latest_version_id: u64,
) -> Result<Vec<ShareDirectoryEntryRow>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("query_share_directory_rows").entered();

    let connection = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("open_share_directory_db").entered();
        open_backup_sqlite_connection(storage, path)?
    };

    let mut statement = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("prepare_share_directory_query").entered();
        connection
            .prepare(
                "SELECT name_id_v2, file_name, mode, size, off_virtual_file \
                 FROM version_list \
                 WHERE pname_id_v2 = ?1 AND version_id = ?2 AND status = 'N' \
                 ORDER BY ((mode & 16384) = 0), lower(file_name), file_name",
            )
            .wrap_err_with(|| {
                format!(
                    "Failed to prepare share directory query for {}",
                    path.display()
                )
            })?
    };

    let mapped_rows = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("query_share_directory_rows").entered();
        statement
            .query_map(
                params![parent_name_id, i64::try_from(latest_version_id)?],
                |row| {
                    Ok(ShareDirectoryEntryRow {
                        name_id: row.get(0)?,
                        file_name: row.get(1)?,
                        mode: row.get(2)?,
                        size: row.get(3)?,
                        off_virtual_file: row.get(4)?,
                    })
                },
            )
            .wrap_err_with(|| {
                format!(
                    "Failed to query share directory rows from {}",
                    path.display()
                )
            })?
    };

    let rows = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("collect_share_directory_rows").entered();
        mapped_rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err_with(|| {
                format!(
                    "Failed to collect share directory rows from {}",
                    path.display()
                )
            })?
    };

    Ok(rows)
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// # Errors
///
/// This function will return an error if the candidate database cannot be
/// opened or a matching manifest cannot be decoded.
pub fn load_candidate_chunk_manifest(
    storage: &BackupStorage,
    path: &Path,
    name_id: &[u8],
) -> Result<Option<CandidateChunkManifest>> {
    if storage.try_metadata(path)?.is_none() {
        return Ok(None);
    }

    let connection = open_backup_sqlite_connection(storage, path)?;

    let Some(cand_id) = connection
        .query_row(
            "SELECT cand_id FROM candid_map WHERE name_id_v2 = ?1",
            params![name_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .wrap_err_with(|| format!("Failed to look up candidate chunk ID in {}", path.display()))?
    else {
        return Ok(None);
    };

    load_candidate_chunk_manifest_by_id(storage, &connection, path, cand_id)
}

fn load_candidate_chunk_manifest_by_id(
    storage: &BackupStorage,
    connection: &Connection,
    path: &Path,
    cand_id: i64,
) -> Result<Option<CandidateChunkManifest>> {
    let mut current_cand_id = cand_id;
    let mut source = CandidateChunkManifestSource::Direct;
    for _ in 0..8 {
        let Some(bytes) = connection
            .query_row(
                "SELECT CAST(cand_chunks AS BLOB) FROM candidate_chunk WHERE cand_id = ?1",
                params![current_cand_id],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .wrap_err_with(|| {
                format!(
                    "Failed to load candidate chunk manifest {current_cand_id} from {}",
                    path.display()
                )
            })?
        else {
            return Ok(None);
        };

        match classify_candidate_chunk_blob(&bytes)? {
            CandidateChunkBlobKind::Manifest => {
                return parse_candidate_chunk_manifest(current_cand_id, source, &bytes).map(Some);
            }
            CandidateChunkBlobKind::FileIndirection { target_cand_id } => {
                if let Some(sidecar_manifest) =
                    load_candidate_chunk_manifest_sidecar(storage, path, target_cand_id)?
                {
                    return Ok(Some(sidecar_manifest));
                }
                source = CandidateChunkManifestSource::FileIndirection;
                current_cand_id = target_cand_id;
            }
            CandidateChunkBlobKind::Ignore => return Ok(None),
        }
    }

    eyre::bail!(
        "Candidate chunk manifest indirection exceeded depth limit starting from {cand_id}"
    );
}

fn load_candidate_chunk_manifest_sidecar(
    storage: &BackupStorage,
    candidate_db_path: &Path,
    cand_id: i64,
) -> Result<Option<CandidateChunkManifest>> {
    if cand_id < 0 {
        return Ok(None);
    }

    let Some(config_dir) = candidate_db_path.parent() else {
        return Ok(None);
    };

    let sidecar_path = config_dir
        .join("@cand_file")
        .join((cand_id / 4096).to_string())
        .join(format!("{cand_id}_1.cand"));
    let Some(sidecar_metadata) = storage.try_metadata(&sidecar_path)? else {
        return Ok(None);
    };
    if !sidecar_metadata.is_file() {
        return Ok(None);
    }

    let bytes = storage.read_all(&sidecar_path).wrap_err_with(|| {
        format!(
            "Failed to read candidate sidecar {}",
            sidecar_path.display()
        )
    })?;
    parse_candidate_chunk_manifest_sidecar(cand_id, &bytes).map(Some)
}

fn parse_candidate_chunk_manifest_sidecar(
    cand_id: i64,
    bytes: &[u8],
) -> Result<CandidateChunkManifest> {
    if bytes.len() < CAND_FILE_HEADER_LEN {
        eyre::bail!(
            "Candidate sidecar manifest {cand_id} has {} bytes, which is too short for the 64-byte header",
            bytes.len()
        );
    }
    if bytes[..4] != CAND_FILE_HEADER_MAGIC {
        eyre::bail!("Candidate sidecar manifest {cand_id} has an unexpected header magic");
    }

    let declared_size = usize::try_from(u32::from_be_bytes([
        bytes[24], bytes[25], bytes[26], bytes[27],
    ]))
    .wrap_err_with(|| format!("Candidate sidecar manifest {cand_id} declares an invalid size"))?;
    if declared_size != bytes.len() {
        eyre::bail!(
            "Candidate sidecar manifest {cand_id} declares {} bytes but file has {} bytes",
            declared_size,
            bytes.len()
        );
    }

    parse_candidate_chunk_manifest(
        cand_id,
        CandidateChunkManifestSource::CandFileSidecar,
        &bytes[CAND_FILE_HEADER_LEN..],
    )
}

fn classify_candidate_chunk_blob(bytes: &[u8]) -> Result<CandidateChunkBlobKind> {
    if bytes.len() >= 40 {
        return Ok(CandidateChunkBlobKind::Manifest);
    }

    if let Some(target_cand_id) = parse_file_candidate_chunk_indirection(bytes)? {
        return Ok(CandidateChunkBlobKind::FileIndirection { target_cand_id });
    }

    Ok(CandidateChunkBlobKind::Ignore)
}

fn parse_file_candidate_chunk_indirection(bytes: &[u8]) -> Result<Option<i64>> {
    if bytes.len() != 12 || &bytes[..4] != b"FILE" {
        return Ok(None);
    }

    let target_cand_id = u64::from_be_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    Ok(Some(i64::try_from(target_cand_id).wrap_err_with(|| {
        format!("FILE candidate indirection target {target_cand_id} exceeds i64")
    })?))
}

fn parse_candidate_chunk_manifest(
    cand_id: i64,
    source: CandidateChunkManifestSource,
    bytes: &[u8],
) -> Result<CandidateChunkManifest> {
    if !bytes.len().is_multiple_of(40) {
        eyre::bail!(
            "Candidate chunk manifest {cand_id} has {} bytes, which is not divisible by 40",
            bytes.len()
        );
    }

    let mut records = Vec::with_capacity(bytes.len() / 40);
    for record_bytes in bytes.chunks_exact(40) {
        let mut md5 = [0_u8; 16];
        md5.copy_from_slice(&record_bytes[..16]);
        records.push(CandidateChunkRecord {
            md5,
            flags: u32::from_be_bytes([
                record_bytes[16],
                record_bytes[17],
                record_bytes[18],
                record_bytes[19],
            ]),
            logical_size: u32::from_be_bytes([
                record_bytes[20],
                record_bytes[21],
                record_bytes[22],
                record_bytes[23],
            ]),
            chunk_ref: u64::from_be_bytes([
                record_bytes[24],
                record_bytes[25],
                record_bytes[26],
                record_bytes[27],
                record_bytes[28],
                record_bytes[29],
                record_bytes[30],
                record_bytes[31],
            ]),
            next_logical_size: u32::from_be_bytes([
                record_bytes[32],
                record_bytes[33],
                record_bytes[34],
                record_bytes[35],
            ]),
            crc32: u32::from_be_bytes([
                record_bytes[36],
                record_bytes[37],
                record_bytes[38],
                record_bytes[39],
            ]),
        });
    }

    Ok(CandidateChunkManifest {
        cand_id,
        source,
        records,
    })
}

fn open_backup_sqlite_connection(storage: &BackupStorage, path: &Path) -> Result<Connection> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("open_backup_sqlite_connection", path = %path.display()).entered();

    ensure_sqlite_sidecars_are_safe(storage, path)?;

    let metadata = storage.metadata(path)?;
    if metadata.len() <= SQLITE_IN_MEMORY_MAX_BYTES {
        return open_in_memory_sqlite_connection(storage, path);
    }

    if let Ok(connection) = open_immutable_readonly_sqlite_connection(path) {
        return Ok(connection);
    }

    open_vfs_sqlite_connection(storage, path)
}

fn open_in_memory_sqlite_connection(storage: &BackupStorage, path: &Path) -> Result<Connection> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("open_in_memory_sqlite_connection", path = %path.display()).entered();

    let bytes = storage.read_all(path)?;
    let mut connection = Connection::open_in_memory()
        .wrap_err_with(|| format!("Failed to open in-memory SQLite for {}", path.display()))?;
    connection
        .deserialize_read_exact(MAIN_DB, Cursor::new(bytes.as_slice()), bytes.len(), true)
        .wrap_err_with(|| {
            format!(
                "Failed to deserialize SQLite database {} into memory",
                path.display()
            )
        })?;
    configure_readonly_sqlite_connection(&connection, path)?;
    Ok(connection)
}

fn open_vfs_sqlite_connection(storage: &BackupStorage, path: &Path) -> Result<Connection> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("open_vfs_sqlite_connection", path = %path.display()).entered();

    let (vfs_name, should_register) = storage.sqlite_vfs_name_for(path)?;
    if should_register {
        sqlite_vfs::register(
            &vfs_name,
            StorageBackedSqliteVfs {
                storage: storage.clone(),
                path: path.to_path_buf(),
            },
            false,
        )
        .wrap_err_with(|| {
            format!(
                "Failed to register storage-backed SQLite VFS {vfs_name} for {}",
                path.display()
            )
        })?;
    }

    let connection = Connection::open_with_flags_and_vfs(
        STORAGE_BACKED_SQLITE_DB_NAME,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        vfs_name.as_str(),
    )
    .wrap_err_with(|| {
        format!(
            "Failed to open {} read-only via storage VFS",
            path.display()
        )
    })?;
    configure_readonly_sqlite_connection(&connection, path)?;
    Ok(connection)
}

fn open_immutable_readonly_sqlite_connection(path: &Path) -> Result<Connection> {
    #[cfg(feature = "tracy")]
    let _span =
        debug_span!("open_immutable_readonly_sqlite_connection", path = %path.display()).entered();

    // For WAL-backed backup databases, prefer SQLite's immutable read-only URI
    // mode. This keeps SQLite from trying to create or mutate sidecar state in
    // the backup directory while still letting SQLite interpret the on-disk WAL
    // metadata safely.
    let uri = sqlite_immutable_readonly_uri(path);
    let connection = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .wrap_err_with(|| {
        format!(
            "Failed to open {} read-only via immutable SQLite URI",
            path.display()
        )
    })?;
    configure_readonly_sqlite_connection(&connection, path)?;
    Ok(connection)
}

fn configure_readonly_sqlite_connection(connection: &Connection, path: &Path) -> Result<()> {
    #[cfg(feature = "tracy")]
    let _span =
        debug_span!("configure_readonly_sqlite_connection", path = %path.display()).entered();

    connection
        .execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")
        .wrap_err_with(|| {
            format!(
                "Failed to configure read-only SQLite pragmas for {}",
                path.display()
            )
        })?;
    Ok(())
}

fn ensure_sqlite_sidecars_are_safe(storage: &BackupStorage, path: &Path) -> Result<()> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("ensure_sqlite_sidecars_are_safe", path = %path.display()).entered();

    let wal_path = sqlite_sidecar_path(path, "-wal");
    if let Some(metadata) = storage.try_metadata(&wal_path)?
        && metadata.is_file()
        && !metadata.is_empty()
    {
        bail!(
            "Refusing to open {} because {} exists and is non-empty",
            path.display(),
            wal_path.display()
        );
    }

    Ok(())
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut path_with_suffix = path.as_os_str().to_os_string();
    path_with_suffix.push(suffix);
    PathBuf::from(path_with_suffix)
}

fn sqlite_immutable_readonly_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(path.len() + 32);
    encoded.push_str("file:");
    for ch in path.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            ' ' => encoded.push_str("%20"),
            '#' => encoded.push_str("%23"),
            '?' => encoded.push_str("%3F"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    encoded
}

#[derive(Debug, Clone)]
struct StorageBackedSqliteVfs {
    storage: BackupStorage,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct StorageBackedSqliteHandle {
    storage: BackupStorage,
    path: PathBuf,
    lock: LockKind,
}

impl DatabaseHandle for StorageBackedSqliteHandle {
    type WalIndex = WalDisabled;

    fn size(&self) -> Result<u64, std::io::Error> {
        #[cfg(feature = "tracy")]
        let _span =
            debug_span!("storage_backed_sqlite_handle_size", path = %self.path.display()).entered();

        self.storage
            .metadata(&self.path)
            .map(|metadata| metadata.len())
            .map_err(report_to_io_error)
    }

    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> Result<(), std::io::Error> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "storage_backed_sqlite_handle_read_exact_at",
            path = %self.path.display(),
            offset,
            len = buf.len()
        )
        .entered();

        let bytes = self
            .storage
            .read_range(&self.path, offset, buf.len())
            .map_err(report_to_io_error)?;
        buf.copy_from_slice(&bytes);
        Ok(())
    }

    fn write_all_at(&mut self, _buf: &[u8], _offset: u64) -> Result<(), std::io::Error> {
        Err(IoError::new(
            ErrorKind::PermissionDenied,
            format!("{} is read-only", self.path.display()),
        ))
    }

    fn sync(&mut self, _data_only: bool) -> Result<(), std::io::Error> {
        Ok(())
    }

    fn set_len(&mut self, _size: u64) -> Result<(), std::io::Error> {
        Err(IoError::new(
            ErrorKind::PermissionDenied,
            format!("{} is read-only", self.path.display()),
        ))
    }

    fn lock(&mut self, lock: LockKind) -> Result<bool, std::io::Error> {
        if matches!(
            lock,
            LockKind::Reserved | LockKind::Pending | LockKind::Exclusive
        ) {
            return Ok(false);
        }

        self.lock = lock;
        Ok(true)
    }

    fn reserved(&mut self) -> Result<bool, std::io::Error> {
        Ok(false)
    }

    fn current_lock(&self) -> Result<LockKind, std::io::Error> {
        Ok(self.lock)
    }

    fn wal_index(&self, _readonly: bool) -> Result<Self::WalIndex, std::io::Error> {
        Ok(WalDisabled)
    }
}

impl Vfs for StorageBackedSqliteVfs {
    type Handle = StorageBackedSqliteHandle;

    fn open(&self, db: &str, opts: OpenOptions) -> Result<Self::Handle, std::io::Error> {
        #[cfg(feature = "tracy")]
        let _span = debug_span!(
            "storage_backed_sqlite_vfs_open",
            path = %self.path.display(),
            db,
            access = ?opts.access,
            kind = ?opts.kind
        )
        .entered();

        if db != STORAGE_BACKED_SQLITE_DB_NAME {
            return Err(IoError::new(
                ErrorKind::NotFound,
                format!("Unknown storage-backed SQLite database {db}"),
            ));
        }

        match opts.kind {
            OpenKind::MainDb => {}
            OpenKind::MainJournal | OpenKind::Wal | OpenKind::SuperJournal => {
                return Err(IoError::new(
                    ErrorKind::NotFound,
                    format!(
                        "SQLite sidecar {db} is not present for {}",
                        self.path.display()
                    ),
                ));
            }
            OpenKind::TempDb
            | OpenKind::TempJournal
            | OpenKind::TransientDb
            | OpenKind::SubJournal => {
                return Err(IoError::new(
                    ErrorKind::PermissionDenied,
                    format!("Unsupported SQLite object kind {:?}", opts.kind),
                ));
            }
        }

        if opts.access != OpenAccess::Read {
            return Err(IoError::new(
                ErrorKind::PermissionDenied,
                format!("{} is read-only", self.path.display()),
            ));
        }

        Ok(StorageBackedSqliteHandle {
            storage: self.storage.clone(),
            path: self.path.clone(),
            lock: LockKind::None,
        })
    }

    fn delete(&self, db: &str) -> Result<(), std::io::Error> {
        Err(IoError::new(
            ErrorKind::PermissionDenied,
            format!("Delete is not supported for storage-backed SQLite database {db}"),
        ))
    }

    fn exists(&self, db: &str) -> Result<bool, std::io::Error> {
        Ok(db == STORAGE_BACKED_SQLITE_DB_NAME)
    }

    fn temporary_name(&self) -> String {
        format!(
            "storage-temp-{}.db",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    }

    fn random(&self, buffer: &mut [i8]) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes();
        let mut seed = [0_u8; 8];
        seed.copy_from_slice(&nanos[..8]);
        let mut state = u64::from_le_bytes(seed);
        for byte in buffer {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let next = u8::try_from((state >> 32) & u64::from(u8::MAX))
                .expect("masked pseudo-random byte should fit in u8");
            *byte = i8::from_ne_bytes([next]);
        }
    }

    fn sleep(&self, duration: Duration) -> Duration {
        thread::sleep(duration);
        duration
    }

    fn access(&self, db: &str, write: bool) -> Result<bool, std::io::Error> {
        Ok(!write && db == STORAGE_BACKED_SQLITE_DB_NAME)
    }

    fn full_pathname<'a>(&self, db: &'a str) -> Result<Cow<'a, str>, std::io::Error> {
        Ok(db.into())
    }
}

fn report_to_io_error(error: eyre::Report) -> IoError {
    if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
        return IoError::new(io_error.kind(), io_error.to_string());
    }

    IoError::other(error)
}

fn query_u64(connection: &Connection, sql: &str) -> Result<u64> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("query_u64").entered();

    let value = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("query_u64_execute").entered();
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .wrap_err_with(|| format!("Failed to execute summary query: {sql}"))?
    };
    u64::try_from(value).wrap_err_with(|| format!("Summary query returned a negative value: {sql}"))
}

#[cfg(test)]
mod tests {
    use super::CandidateChunkManifestSource;
    use super::ShareDirectoryQueryCache;
    use super::load_candidate_chunk_manifest;
    use super::open_vfs_sqlite_connection;
    use super::sqlite_immutable_readonly_uri;
    use crate::hyper::storage::BackupStorage;
    use rusqlite::params;
    use std::path::Path;

    fn open_storage(path: &Path) -> BackupStorage {
        BackupStorage::open(path).expect("backup storage should open")
    }

    #[test]
    fn caches_share_directory_rows_in_memory() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let db_path = temp_dir.path().join("1.db");
        let connection = rusqlite::Connection::open(&db_path).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE version_list(
                    name_id_v2 BLOB,
                    file_name TEXT,
                    mode INTEGER,
                    size INTEGER,
                    off_virtual_file INTEGER,
                    pname_id_v2 BLOB,
                    version_id INTEGER,
                    status TEXT
                );",
            )
            .expect("schema should create");
        connection
            .execute(
                "INSERT INTO version_list(
                    name_id_v2, file_name, mode, size, off_virtual_file, pname_id_v2, version_id, status
                ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    vec![0x10_u8, 0x20],
                    "child.txt",
                    0x8000_u32,
                    123_i64,
                    456_i64,
                    vec![0xAA_u8, 0xBB],
                    7_i64,
                    "N",
                ],
            )
            .expect("row should insert");
        drop(connection);

        let cache = ShareDirectoryQueryCache::default();
        let storage = open_storage(temp_dir.path());
        let rows = cache
            .list_rows(&storage, &db_path, &[0xAA, 0xBB])
            .expect("first cached query should succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_name, "child.txt");

        std::fs::remove_file(&db_path).expect("db should remove after first load");

        let cached_rows = cache
            .list_rows(&storage, &db_path, &[0xAA, 0xBB])
            .expect("cached query should succeed after file removal");
        assert_eq!(cached_rows, rows);
    }

    #[test]
    fn parses_candidate_chunk_manifest_records() {
        let path = tempfile::NamedTempFile::new().expect("temp db should create");
        let connection = rusqlite::Connection::open(path.path()).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE candid_map(name_id_v2 BLOB, cand_id INTEGER);
                 CREATE TABLE candidate_chunk(cand_id INTEGER, cand_chunks BLOB, db_version INTEGER);",
            )
            .expect("schema should create");

        let manifest: [u8; 80] = [
            0x43, 0x1E, 0x19, 0xAE, 0x33, 0x4A, 0xF0, 0x13, 0x76, 0xC9, 0x12, 0x66, 0x48, 0xFF,
            0x95, 0xBE, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x1E, 0x83, 0x00, 0x00, 0x00, 0x02,
            0xA5, 0x28, 0xBF, 0xFE, 0x00, 0x00, 0x1C, 0xFA, 0xE5, 0xE6, 0x4E, 0x4A, 0x66, 0x7B,
            0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A, 0xA1, 0x75, 0xED,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x1C, 0xFA, 0x00, 0x00, 0x00, 0x02, 0xA5, 0x28,
            0xC0, 0x1B, 0x00, 0x00, 0x1C, 0xE7, 0x37, 0x1D, 0xB5, 0x62,
        ];
        connection
            .execute(
                "INSERT INTO candid_map(name_id_v2, cand_id) VALUES(?1, ?2)",
                params![vec![0xAA_u8, 0xBB, 0xCC], 42_i64],
            )
            .expect("map row should insert");
        connection
            .execute(
                "INSERT INTO candidate_chunk(cand_id, cand_chunks, db_version) VALUES(?1, ?2, 2)",
                params![42_i64, manifest.to_vec()],
            )
            .expect("manifest row should insert");

        let storage = open_storage(path.path().parent().expect("temp file should have parent"));
        let loaded = load_candidate_chunk_manifest(&storage, path.path(), &[0xAA, 0xBB, 0xCC])
            .expect("manifest should load")
            .expect("manifest should exist");
        assert_eq!(loaded.cand_id, 42);
        assert_eq!(loaded.records.len(), 2);
        assert_eq!(loaded.records[0].flags, 1);
        assert_eq!(loaded.records[0].logical_size, 0x1E83);
        assert_eq!(loaded.records[0].chunk_ref, 0x0000_0002_A528_BFFE);
        assert_eq!(loaded.records[0].next_logical_size, 0x1CFA);
        assert_eq!(loaded.records[0].crc32, 0xE5E6_4E4A);
        assert_eq!(loaded.records[1].logical_size, 0x1CFA);
        assert_eq!(
            loaded.total_logical_size(),
            u64::from(0x1E83_u32 + 0x1CFA_u32)
        );
    }

    #[test]
    fn ignores_short_non_record_candidate_chunk_blob() {
        let path = tempfile::NamedTempFile::new().expect("temp db should create");
        let connection = rusqlite::Connection::open(path.path()).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE candid_map(name_id_v2 BLOB, cand_id INTEGER);
                 CREATE TABLE candidate_chunk(cand_id INTEGER, cand_chunks BLOB, db_version INTEGER);",
            )
            .expect("schema should create");

        connection
            .execute(
                "INSERT INTO candid_map(name_id_v2, cand_id) VALUES(?1, ?2)",
                params![vec![0xAA_u8, 0xBB, 0xCC], 2241371_i64],
            )
            .expect("map row should insert");
        connection
            .execute(
                "INSERT INTO candidate_chunk(cand_id, cand_chunks, db_version) VALUES(?1, ?2, 2)",
                params![2241371_i64, b"SHORT-BLOB".to_vec()],
            )
            .expect("short blob row should insert");

        let storage = open_storage(path.path().parent().expect("temp file should have parent"));
        let loaded = load_candidate_chunk_manifest(&storage, path.path(), &[0xAA, 0xBB, 0xCC])
            .expect("load should succeed");
        assert_eq!(loaded, None);
    }

    #[test]
    fn follows_file_candidate_chunk_indirection_to_manifest() {
        let path = tempfile::NamedTempFile::new().expect("temp db should create");
        let connection = rusqlite::Connection::open(path.path()).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE candid_map(name_id_v2 BLOB, cand_id INTEGER);
                 CREATE TABLE candidate_chunk(cand_id INTEGER, cand_chunks BLOB, db_version INTEGER);",
            )
            .expect("schema should create");

        connection
            .execute(
                "INSERT INTO candid_map(name_id_v2, cand_id) VALUES(?1, ?2)",
                params![vec![0xAA_u8, 0xBB, 0xCC], 7_i64],
            )
            .expect("map row should insert");
        connection
            .execute(
                "INSERT INTO candidate_chunk(cand_id, cand_chunks, db_version) VALUES(?1, ?2, 2)",
                params![7_i64, b"FILE\0\0\0\0\0\0\0*".to_vec()],
            )
            .expect("FILE indirection row should insert");

        let manifest: [u8; 40] = [
            0x43, 0x1E, 0x19, 0xAE, 0x33, 0x4A, 0xF0, 0x13, 0x76, 0xC9, 0x12, 0x66, 0x48, 0xFF,
            0x95, 0xBE, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x1E, 0x83, 0x00, 0x00, 0x00, 0x02,
            0xA5, 0x28, 0xBF, 0xFE, 0x00, 0x00, 0x1C, 0xFA, 0xE5, 0xE6, 0x4E, 0x4A,
        ];
        connection
            .execute(
                "INSERT INTO candidate_chunk(cand_id, cand_chunks, db_version) VALUES(?1, ?2, 2)",
                params![42_i64, manifest.to_vec()],
            )
            .expect("manifest row should insert");

        let storage = open_storage(path.path().parent().expect("temp file should have parent"));
        let loaded = load_candidate_chunk_manifest(&storage, path.path(), &[0xAA, 0xBB, 0xCC])
            .expect("manifest should load")
            .expect("manifest should exist");
        assert_eq!(loaded.cand_id, 42);
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].flags, 1);
        assert_eq!(loaded.records[0].logical_size, 0x1E83);
        assert_eq!(loaded.records[0].chunk_ref, 0x0000_0002_A528_BFFE);
        assert_eq!(loaded.records[0].next_logical_size, 0x1CFA);
        assert_eq!(loaded.records[0].crc32, 0xE5E6_4E4A);
    }

    #[test]
    fn follows_file_candidate_chunk_indirection_to_cand_file_sidecar_manifest() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let db_path = temp_dir.path().join("candidate_chunk.db");
        let connection = rusqlite::Connection::open(&db_path).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE candid_map(name_id_v2 BLOB, cand_id INTEGER);
                 CREATE TABLE candidate_chunk(cand_id INTEGER, cand_chunks BLOB, db_version INTEGER);",
            )
            .expect("schema should create");

        connection
            .execute(
                "INSERT INTO candid_map(name_id_v2, cand_id) VALUES(?1, ?2)",
                params![vec![0xAA_u8, 0xBB, 0xCC], 7_i64],
            )
            .expect("map row should insert");
        connection
            .execute(
                "INSERT INTO candidate_chunk(cand_id, cand_chunks, db_version) VALUES(?1, ?2, 2)",
                params![7_i64, b"FILE\0\0\0\0\0\0\0*".to_vec()],
            )
            .expect("FILE indirection row should insert");

        let sidecar_dir = temp_dir.path().join("@cand_file").join("0");
        std::fs::create_dir_all(&sidecar_dir).expect("sidecar dir should create");
        let manifest: [u8; 80] = [
            0x43, 0x1E, 0x19, 0xAE, 0x33, 0x4A, 0xF0, 0x13, 0x76, 0xC9, 0x12, 0x66, 0x48, 0xFF,
            0x95, 0xBE, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x1E, 0x83, 0x00, 0x00, 0x00, 0x02,
            0xA5, 0x28, 0xBF, 0xFE, 0x00, 0x00, 0x1C, 0xFA, 0xE5, 0xE6, 0x4E, 0x4A, 0x66, 0x7B,
            0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A, 0xA1, 0x75, 0xED,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x1C, 0xFA, 0x00, 0x00, 0x00, 0x02, 0xA5, 0x28,
            0xC0, 0x1B, 0x00, 0x00, 0x1C, 0xE7, 0x37, 0x1D, 0xB5, 0x62,
        ];
        let mut sidecar = Vec::with_capacity(64 + manifest.len());
        sidecar.extend_from_slice(&[0x70, 0x53, 0xA8, 0x6E]);
        sidecar.extend_from_slice(&[0; 20]);
        sidecar.extend_from_slice(
            &(u32::try_from(64 + manifest.len()).expect("len fits u32")).to_be_bytes(),
        );
        sidecar.extend_from_slice(&[0; 36]);
        sidecar.extend_from_slice(&manifest);
        std::fs::write(sidecar_dir.join("42_1.cand"), sidecar).expect("sidecar should write");

        let storage = open_storage(temp_dir.path());
        let loaded = load_candidate_chunk_manifest(&storage, &db_path, &[0xAA, 0xBB, 0xCC])
            .expect("manifest should load")
            .expect("manifest should exist");
        assert_eq!(loaded.cand_id, 42);
        assert_eq!(loaded.source, CandidateChunkManifestSource::CandFileSidecar);
        assert_eq!(loaded.records.len(), 2);
        assert_eq!(loaded.records[0].logical_size, 0x1E83);
        assert_eq!(loaded.records[0].chunk_ref, 0x0000_0002_A528_BFFE);
        assert_eq!(loaded.records[0].next_logical_size, 0x1CFA);
        assert_eq!(loaded.records[0].crc32, 0xE5E6_4E4A);
    }

    #[test]
    fn opens_large_candidate_db_via_storage_vfs() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let db_path = temp_dir.path().join("candidate_chunk.db");
        let connection = rusqlite::Connection::open(&db_path).expect("temp db should open");
        connection
            .execute_batch(
                "CREATE TABLE candid_map(name_id_v2 BLOB, cand_id INTEGER);
                 CREATE TABLE candidate_chunk(cand_id INTEGER, cand_chunks BLOB, db_version INTEGER);",
            )
            .expect("schema should create");
        connection
            .execute(
                "INSERT INTO candid_map(name_id_v2, cand_id) VALUES(?1, ?2)",
                params![vec![0xAA_u8, 0xBB, 0xCC], 42_i64],
            )
            .expect("map row should insert");
        drop(connection);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .expect("db should reopen for resize")
            .set_len(super::SQLITE_IN_MEMORY_MAX_BYTES + 1)
            .expect("db should resize past the in-memory threshold");

        let storage = open_storage(temp_dir.path());

        let connection = open_vfs_sqlite_connection(&storage, &db_path)
            .expect("storage VFS should open the large candidate db");
        let cand_id: i64 = connection
            .query_row(
                "SELECT cand_id FROM candid_map WHERE name_id_v2 = ?1",
                params![vec![0xAA_u8, 0xBB, 0xCC]],
                |row| row.get(0),
            )
            .expect("query should succeed via storage VFS");
        assert_eq!(cand_id, 42);
    }

    #[test]
    fn preserves_unexpected_eof_for_sqlite_short_reads() {
        let error = eyre::eyre!(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));

        let io_error = super::report_to_io_error(error);

        assert_eq!(io_error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn builds_windows_safe_immutable_sqlite_uri() {
        let uri =
            sqlite_immutable_readonly_uri(Path::new(r"J:\nas backup\Config\candidate_chunk.db"));

        assert_eq!(
            uri,
            "file:J:/nas%20backup/Config/candidate_chunk.db?mode=ro&immutable=1"
        );
    }
}
