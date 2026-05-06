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
    pub command: Option<Command>,
}

impl PartialEq for Cli {
    fn eq(&self, other: &Self) -> bool {
        // Ignore builtins in comparison since FigueBuiltins doesn't implement PartialEq
        self.global_args == other.global_args && self.command == other.command
    }
}

impl Cli {
    fn command_or_default(self) -> Command {
        self.command
            .unwrap_or(Command::Ui(UiArgs { bkpi_path: None }))
    }

    /// # Errors
    ///
    /// This function will return an error if the tokio runtime cannot be built or if the command fails.
    pub fn invoke(self) -> eyre::Result<()> {
        let command = self.command_or_default();

        if let Command::Ui(args) = command {
            return args.invoke();
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .wrap_err("Failed to build tokio runtime")?;
        runtime.block_on(async move { command.invoke().await })?;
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

#[cfg(test)]
mod tests {
    use super::Cli;
    use super::Command;
    use super::UiArgs;

    #[test]
    fn defaults_missing_subcommand_to_ui() {
        let cli: Cli = figue::from_slice(&[]).unwrap();
        assert_eq!(cli.command, None);
        assert_eq!(
            cli.command_or_default(),
            Command::Ui(UiArgs { bkpi_path: None })
        );
    }

    #[test]
    fn parses_global_flags_without_a_subcommand() {
        let cli: Cli = figue::from_slice(&["--log-filter", "trace"]).unwrap();
        assert_eq!(cli.global_args.log_filter.as_deref(), Some("trace"));
        assert_eq!(cli.command, None);
    }
}
