use eyre::Context;
use eyre::Result;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::params;
use std::path::Path;
use std::path::PathBuf;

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

/// # Errors
///
/// This function will return an error if the database file cannot be opened
/// read-only or if the expected `file_info` table cannot be queried.
pub fn summarize_file_info_db(path: &Path) -> Result<FileInfoDatabaseSummary> {
    let file_size_bytes = std::fs::metadata(path)
        .wrap_err_with(|| format!("Failed to stat {}", path.display()))?
        .len();
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .wrap_err_with(|| format!("Failed to open {} read-only", path.display()))?;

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
    path: &Path,
    parent_name_id: &[u8],
) -> Result<Vec<ShareDirectoryEntryRow>> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .wrap_err_with(|| format!("Failed to open {} read-only", path.display()))?;
    let latest_version_id = query_u64(
        &connection,
        "SELECT COALESCE(MAX(version_id), 0) FROM version_list",
    )?;

    let mut statement = connection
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
        })?;

    let rows = statement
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
        .collect::<rusqlite::Result<Vec<_>>>()
        .wrap_err_with(|| {
            format!(
                "Failed to collect share directory rows from {}",
                path.display()
            )
        })?;

    Ok(rows)
}

fn query_u64(connection: &Connection, sql: &str) -> Result<u64> {
    let value = connection
        .query_row(sql, [], |row| row.get::<_, i64>(0))
        .wrap_err_with(|| format!("Failed to execute summary query: {sql}"))?;
    u64::try_from(value).wrap_err_with(|| format!("Summary query returned a negative value: {sql}"))
}
