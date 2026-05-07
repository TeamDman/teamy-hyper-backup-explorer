use eyre::Context;
use eyre::Result;
use facet::Facet;
use std::fmt;
use std::path::Path;
use crate::hyper::storage::BackupStorage;

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct BackupVersion {
    pub major: u64,
    pub minor: u64,
    pub sub_minor: u64,
}

impl fmt::Display for BackupVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.sub_minor)
    }
}

#[derive(Facet, Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardConfigSnapshot {
    pub issue_fix: Option<u64>,
    pub last_rollback: Option<u64>,
    pub last_write_begin: Option<u64>,
    pub reentrant_action: Option<u64>,
    pub reentrant_force_commit: Option<bool>,
    pub reentrant_no_rollback: Option<bool>,
    pub state: Option<String>,
    pub version: Option<u64>,
}

/// # Errors
///
/// This function will return an error if the version file cannot be read or
/// if its JSON content does not match the expected version shape.
pub fn read_backup_version(storage: &BackupStorage, path: &Path) -> Result<BackupVersion> {
    let text = storage
        .read_to_string(path)
        .wrap_err_with(|| format!("Failed to read {}", path.display()))?;
    facet_json::from_str(&text)
        .wrap_err_with(|| format!("Failed to parse version json at {}", path.display()))
}

/// # Errors
///
/// This function will return an error if the guard config file cannot be read
/// or if its JSON content does not match the expected snapshot shape.
pub fn read_guard_config(storage: &BackupStorage, path: &Path) -> Result<GuardConfigSnapshot> {
    let text = storage
        .read_to_string(path)
        .wrap_err_with(|| format!("Failed to read {}", path.display()))?;
    facet_json::from_str(&text)
        .wrap_err_with(|| format!("Failed to parse guard config at {}", path.display()))
}
