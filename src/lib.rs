#![deny(clippy::disallowed_methods)]
#![deny(clippy::disallowed_macros)]

pub mod annicuration;
pub mod cli;
pub mod hyper;
pub mod logging_init;
pub mod paths;
pub mod ui;

use crate::cli::Cli;
use std::ffi::OsString;

/// Version string combining package version and git revision.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (rev ",
    env!("GIT_REVISION"),
    ")"
);

/// Entrypoint for the program.
///
/// # Errors
///
/// This function will return an error if `color_eyre` installation, CLI parsing, logging initialization, or command execution fails.
///
/// # Panics
///
/// Panics if the CLI schema is invalid (should never happen with correct code).
pub fn main() -> eyre::Result<()> {
    // Install color_eyre for better error reports
    color_eyre::install()?;

    #[cfg(windows)]
    {
        // Enable ANSI support on Windows
        // This fails in a pipe scenario, so we ignore the error
        let _ = teamy_windows::console::enable_ansi_support();

        // Warn if UTF-8 is not enabled on Windows
        #[cfg(windows)]
        teamy_windows::string::warn_if_utf8_not_enabled();
    };

    // Parse command line arguments using figue
    // unwrap() is figue's intended CLI entry behavior:
    // it exits with proper codes for --help/--version/completions/parse-errors.
    let cli: Cli = figue::Driver::new(
        figue::builder::<Cli>()
            .expect("schema should be valid")
            .cli(move |cli| cli.args_os(default_cli_args(std::env::args_os().skip(1))).strict())
            .help(move |help| {
                help.version(VERSION)
                    .include_implementation_source_file(true)
                    .include_implementation_git_url(
                        "TeamDman/teamy-hyper-backup-explorer",
                        env!("GIT_REVISION"),
                    )
            })
            .build(),
    )
    .run()
    .unwrap();

    // Initialize logging
    logging_init::init_logging(&cli.global_args)?;

    // Invoke whatever command was requested
    cli.invoke()?;
    Ok(())
}

fn default_cli_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = args.into_iter().collect::<Vec<_>>();
    if args.is_empty() {
        args.push(OsString::from("ui"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::default_cli_args;
    use std::ffi::OsString;

    #[test]
    fn defaults_to_ui_when_no_args_are_provided() {
        assert_eq!(default_cli_args(Vec::<OsString>::new()), vec![OsString::from("ui")]);
    }

    #[test]
    fn preserves_existing_args_when_present() {
        let args = vec![OsString::from("open"), OsString::from("backup.bkpi")];
        assert_eq!(default_cli_args(args.clone()), args);
    }
}
