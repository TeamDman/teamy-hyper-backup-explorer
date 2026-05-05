pub mod cache;
pub mod facet_shape;
pub mod global_args;
pub mod home;
pub mod open;
pub mod ui;
pub mod validate;

use crate::cli::cache::CacheArgs;
use crate::cli::global_args::GlobalArgs;
use crate::cli::home::HomeArgs;
use crate::cli::open::OpenArgs;
use crate::cli::ui::UiArgs;
use crate::cli::validate::ValidateArgs;
use arbitrary::Arbitrary;
use eyre::Context;
use facet::Facet;
use figue::FigueBuiltins;
use figue::{self as args};

/// Bootstrap utilities and read-only backup session entrypoints.
///
/// The current scaffold focuses on logging, path resolution, and the first read-only
/// backup opening flow used while reverse engineering Synology Hyper Backup Explorer.
///
/// Environment variables:
/// - `TEAMY_HYPER_BACKUP_EXPLORER_HOME_DIR` overrides the resolved application home directory.
/// - `TEAMY_HYPER_BACKUP_EXPLORER_CACHE_DIR` overrides the resolved cache directory.
/// - `RUST_LOG` provides a tracing filter when `--log-filter` is omitted.
#[derive(Facet, Arbitrary, Debug)]
pub struct Cli {
    /// Global arguments (`debug`, `log_filter`, `log_file`).
    #[facet(flatten)]
    pub global_args: GlobalArgs,

    /// Standard CLI options (help, version, completions).
    #[facet(flatten)]
    #[arbitrary(default)]
    pub builtins: FigueBuiltins,

    /// The command to run.
    #[facet(args::subcommand)]
    pub command: Command,
}

impl PartialEq for Cli {
    fn eq(&self, other: &Self) -> bool {
        // Ignore builtins in comparison since FigueBuiltins doesn't implement PartialEq
        self.global_args == other.global_args && self.command == other.command
    }
}

impl Cli {
    /// # Errors
    ///
    /// This function will return an error if the tokio runtime cannot be built or if the command fails.
    pub fn invoke(self) -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .wrap_err("Failed to build tokio runtime")?;
        runtime.block_on(async move { self.command.invoke().await })?;
        Ok(())
    }
}

/// Bootstrap commands for local project directories.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
#[repr(u8)]
pub enum Command {
    /// Cache-related commands.
    Cache(CacheArgs),
    /// Home-related commands.
    Home(HomeArgs),
    /// Open a backup in a read-only session.
    Open(OpenArgs),
    /// Open a native UI for exploring a backup.
    Ui(UiArgs),
    /// Validate a virtual file or directory by reading files through extraction and decoding known file types.
    Validate(ValidateArgs),
}

impl Command {
    /// # Errors
    ///
    /// This function will return an error if the subcommand fails.
    pub async fn invoke(self) -> eyre::Result<()> {
        match self {
            Command::Cache(args) => args.invoke().await,
            Command::Home(args) => args.invoke().await,
            Command::Open(args) => args.invoke().await,
            Command::Ui(args) => args.invoke(),
            Command::Validate(args) => args.invoke().await,
        }
    }
}
