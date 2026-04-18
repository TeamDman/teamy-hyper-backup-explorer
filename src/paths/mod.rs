mod app_home;
mod cache;

pub use app_home::*;
pub use cache::*;

pub const APP_HOME_ENV_VAR: &str = "TEAMY_HYPER_BACKUP_EXPLORER_HOME_DIR";
pub const APP_HOME_DIR_NAME: &str = "teamy-hyper-backup-explorer";

pub const APP_CACHE_ENV_VAR: &str = "TEAMY_HYPER_BACKUP_EXPLORER_CACHE_DIR";
pub const APP_CACHE_DIR_NAME: &str = "teamy-hyper-backup-explorer";
