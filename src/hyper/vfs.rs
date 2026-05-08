use crate::hyper::archive::BackupArchive;
use crate::hyper::sqlite::ShareDirectoryEntryRow;
use eyre::Result;
use eyre::bail;
use md5::Digest;
use md5::Md5;
#[cfg(feature = "tracy")]
use tracing::debug_span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub off_virtual_file: Option<u64>,
    pub(crate) name_id: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VirtualPath {
    components: Vec<String>,
}

impl VirtualPath {
    #[must_use]
    pub fn render(&self) -> String {
        if self.components.is_empty() {
            return "/".to_string();
        }

        format!("/{}", self.components.join("/"))
    }

    /// # Errors
    ///
    /// This function will return an error if the path attempts to navigate
    /// above the virtual root.
    pub fn resolve(&self, input: &str) -> Result<Self> {
        let is_absolute = input.starts_with('/');
        let mut components = if is_absolute {
            Vec::new()
        } else {
            self.components.clone()
        };

        for part in input.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if components.pop().is_none() {
                        bail!("Cannot navigate above the virtual root");
                    }
                }
                part => components.push(part.to_string()),
            }
        }

        Ok(Self { components })
    }

    fn is_root(&self) -> bool {
        self.components.is_empty()
    }

    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.components.last().map(String::as_str)
    }

    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }

        let mut components = self.components.clone();
        components.pop();
        Some(Self { components })
    }

    fn share_name(&self) -> Option<&str> {
        self.components.first().map(String::as_str)
    }

    fn descendants(&self) -> &[String] {
        self.components.get(1..).unwrap_or(&[])
    }
}

impl DirectoryEntry {
    #[must_use]
    pub fn render(&self) -> String {
        match self.kind {
            EntryKind::Directory => format!("DIR  {}", self.name),
            EntryKind::File => match self.off_virtual_file {
                Some(off_virtual_file) => {
                    format!(
                        "FILE {}  size={}  off_virtual_file={off_virtual_file}",
                        self.name, self.size
                    )
                }
                None => format!("FILE {}  size={}", self.name, self.size),
            },
        }
    }

    #[must_use]
    pub fn name_id(&self) -> Option<&[u8]> {
        self.name_id.as_deref()
    }
}

/// # Errors
///
/// This function will return an error if the virtual path cannot be resolved
/// from the backup share metadata databases.
pub fn list_directory(archive: &BackupArchive, path: &VirtualPath) -> Result<Vec<DirectoryEntry>> {
    if path.is_root() {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("list_root_shares").entered();
        return list_root_shares(archive);
    }

    #[cfg(feature = "tracy")]
    let _span = debug_span!("list_directory").entered();

    let Some(share_name) = path.share_name() else {
        bail!("Virtual path {} is missing a share name", path.render());
    };
    let shares = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("list_directory_root_shares").entered();
        list_root_shares(archive)?
    };
    let share = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("list_directory_match_share_name").entered();
        find_unique_path_match(&shares, share_name, path, |entry| entry.name.as_str())?
            .ok_or_else(|| eyre::eyre!("Virtual path {} does not exist", path.render()))?
    };
    let share_db_path = archive.share_root_dir().join(&share.name).join("1.db");
    if !archive.storage().is_file(&share_db_path)? {
        bail!("Share database {} does not exist", share_db_path.display());
    }

    let mut parent_name_id = share_root_name_id();
    for segment in path.descendants() {
        let entries = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("list_directory_load_segment_children").entered();
            archive.list_share_directory_rows(&share_db_path, &parent_name_id)?
        };
        let child = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("list_directory_match_segment").entered();
            find_unique_path_match(&entries, segment, path, |entry| entry.file_name.as_str())?
                .ok_or_else(|| eyre::eyre!("Virtual path {} does not exist", path.render()))?
        };

        {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("list_directory_validate_segment_directory").entered();
            if !is_directory_mode(child.mode) {
                bail!(
                    "{} is not a directory in {}",
                    child.file_name,
                    path.render()
                );
            }
        }

        parent_name_id.clone_from(&child.name_id);
    }

    let entries = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("list_directory_load_target_children").entered();
        archive.list_share_directory_rows(&share_db_path, &parent_name_id)?
    };
    {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("list_directory_map_rows").entered();
        Ok(entries.into_iter().map(map_share_row).collect())
    }
}

/// # Errors
///
/// This function will return an error if the provided entry is not a
/// directory, is missing its backing `name_id`, or if its children cannot be
/// queried from the backup share database.
pub fn list_directory_from_entry(
    archive: &BackupArchive,
    path: &VirtualPath,
    entry: &DirectoryEntry,
) -> Result<Vec<DirectoryEntry>> {
    if path.is_root() {
        return list_root_shares(archive);
    }

    if entry.kind != EntryKind::Directory {
        bail!("{} is not a directory in {}", entry.name, path.render());
    }

    let Some(parent_name_id) = entry.name_id() else {
        bail!(
            "Directory entry {} in {} is missing the backing name_id",
            entry.name,
            path.render()
        );
    };

    let Some(share_name) = path.share_name() else {
        bail!("Virtual path {} is missing a share name", path.render());
    };

    let share_db_path = archive.share_root_dir().join(share_name).join("1.db");
    if !archive.storage().is_file(&share_db_path)? {
        bail!("Share database {} does not exist", share_db_path.display());
    }

    let entries = archive.list_share_directory_rows(&share_db_path, parent_name_id)?;
    Ok(entries.into_iter().map(map_share_row).collect())
}

/// # Errors
///
/// This function will return an error if the requested virtual entry cannot be
/// resolved from the backup metadata databases.
pub fn resolve_entry(archive: &BackupArchive, path: &VirtualPath) -> Result<DirectoryEntry> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("resolve_entry").entered();

    let Some(parent) = path.parent() else {
        bail!("The virtual root does not resolve to a concrete entry");
    };
    let Some(name) = path.file_name() else {
        bail!("Missing entry name in virtual path {}", path.render());
    };

    let entries = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("resolve_entry_list_parent_directory").entered();
        list_directory(archive, &parent)?
    };
    {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("resolve_entry_match_name").entered();
        find_unique_path_match(&entries, name, path, |entry| entry.name.as_str())?
    }
    .cloned()
    .ok_or_else(|| eyre::eyre!("Virtual path {} does not exist", path.render()))
}

fn find_unique_path_match<'a, T>(
    entries: &'a [T],
    requested: &str,
    path: &VirtualPath,
    name_of: impl Fn(&T) -> &str,
) -> Result<Option<&'a T>> {
    if let Some(exact_match) = entries.iter().find(|entry| name_of(entry) == requested) {
        return Ok(Some(exact_match));
    }

    let mut case_insensitive_matches = entries
        .iter()
        .filter(|entry| name_of(entry).eq_ignore_ascii_case(requested));
    let Some(first_match) = case_insensitive_matches.next() else {
        return Ok(None);
    };

    if case_insensitive_matches.next().is_some() {
        bail!(
            "Virtual path {} is ambiguous because multiple entries match {} ignoring ASCII case",
            path.render(),
            requested,
        );
    }

    Ok(Some(first_match))
}

fn list_root_shares(archive: &BackupArchive) -> Result<Vec<DirectoryEntry>> {
    let mut shares = archive
        .storage()
        .read_dir(archive.share_root_dir())?
        .into_iter()
        .filter(|entry| entry.metadata().is_dir())
        .filter_map(|entry| {
            let share_db_path = entry.path().join("1.db");
            archive
                .storage()
                .try_metadata(&share_db_path)
                .ok()
                .and_then(|metadata| {
                    metadata
                        .is_some_and(|metadata| metadata.is_file())
                        .then(|| DirectoryEntry {
                            name: entry.file_name().to_string(),
                            kind: EntryKind::Directory,
                            size: 0,
                            off_virtual_file: None,
                            name_id: None,
                        })
                })
        })
        .collect::<Vec<_>>();
    shares.sort_by_cached_key(|entry| entry.name.to_ascii_lowercase());
    Ok(shares)
}

fn map_share_row(row: ShareDirectoryEntryRow) -> DirectoryEntry {
    DirectoryEntry {
        name: row.file_name,
        kind: if is_directory_mode(row.mode) {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        size: row.size,
        off_virtual_file: u64::try_from(row.off_virtual_file).ok(),
        name_id: Some(row.name_id),
    }
}

fn is_directory_mode(mode: u32) -> bool {
    (mode & 0x4000) != 0
}

fn share_root_name_id() -> Vec<u8> {
    let digest = Md5::digest(b".");
    let mut root_name_id = Vec::with_capacity(20);
    root_name_id.extend_from_slice(&digest[..4]);
    root_name_id.extend_from_slice(&digest);
    root_name_id
}
