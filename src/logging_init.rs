use crate::cli::global_args::GlobalArgs;
use chrono::Local;
use eyre::bail;
use std::fs::File;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use tracing::debug;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, PartialEq, Eq)]
enum LogFilterSelection {
    Explicit(String),
    Default(LevelFilter),
}

fn select_log_filter(global_args: &GlobalArgs) -> eyre::Result<LogFilterSelection> {
    match (global_args.debug, global_args.log_filter.as_deref()) {
        (true, Some(_)) => bail!("cannot specify log filter with --debug"),
        (false, Some(filter)) => Ok(LogFilterSelection::Explicit(filter.to_owned())),
        (true, None) => Ok(LogFilterSelection::Default(LevelFilter::DEBUG)),
        (false, None) => Ok(LogFilterSelection::Default(LevelFilter::INFO)),
    }
}

fn build_cli_env_filter(global_args: &GlobalArgs) -> eyre::Result<EnvFilter> {
    let builder = EnvFilter::builder();
    match select_log_filter(global_args)? {
        LogFilterSelection::Explicit(filter) => {
            Ok(builder.with_default_directive(LevelFilter::from_str(&filter)?.into()).from_env()?)
        }
        LogFilterSelection::Default(level) => Ok(builder.with_default_directive(level.into()).from_env()?),
    }
}

#[cfg(feature = "tracy")]
fn build_trace_env_filter() -> eyre::Result<EnvFilter> {
    Ok(EnvFilter::builder()
        .with_default_directive(LevelFilter::TRACE.into())
        .parse("")?)
}

fn resolve_json_log_path(log_file: Option<&str>) -> Option<PathBuf> {
    match log_file {
        None => None,
        Some(path) if PathBuf::from(path).is_dir() => {
            let timestamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
            let filename = format!("log_{timestamp}.ndjson");
            Some(PathBuf::from(path).join(filename))
        }
        Some(path) => Some(PathBuf::from(path)),
    }
}

/// Initialize logging based on the provided configuration.
///
/// # Errors
///
/// This function will return an error if creating the log file or directories fails.
///
/// # Panics
///
/// This function may panic if locking or cloning the log file handle fails.
pub fn init_logging(global_args: &GlobalArgs) -> eyre::Result<()> {
    let subscriber = Registry::default();

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_file(cfg!(debug_assertions))
        .with_line_number(cfg!(debug_assertions))
        .with_target(true)
        .with_writer(std::io::stderr)
        .pretty()
        .without_time();
    let stderr_layer = stderr_layer.with_filter(build_cli_env_filter(global_args)?);
    let subscriber = subscriber.with(stderr_layer);

    let json_log_path = resolve_json_log_path(global_args.log_file.as_deref());
    let json_layer = if let Some(ref json_log_path) = json_log_path {
        if let Some(parent) = json_log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(json_log_path)?;
        let file = Arc::new(Mutex::new(file));
        let json_writer = BoxMakeWriter::new(move || {
            file.lock()
                .expect("failed to lock json log file")
                .try_clone()
                .expect("failed to clone json log file handle")
        });

        let json_layer = tracing_subscriber::fmt::layer()
            .json()
            .with_file(true)
            .with_target(false)
            .with_line_number(true)
            .with_writer(json_writer)
            .with_filter(build_cli_env_filter(global_args)?);
        Some(json_layer)
    } else {
        None
    };
    let subscriber = subscriber.with(json_layer);

    #[cfg(all(feature = "tracy", not(test)))]
    let subscriber = subscriber.with(tracing_tracy::TracyLayer::default().with_filter(build_trace_env_filter()?));

    if let Err(error) = subscriber.try_init() {
        eprintln!(
            "Failed to initialize tracing subscriber - are you running `cargo test`? If so, multiple test entrypoints may be running from the same process. https://github.com/tokio-rs/console/issues/505 : {error}"
        );
        return Ok(());
    }

    #[cfg(all(feature = "tracy", not(test)))]
    tracing::info!(
        "Tracy profiling layer added, memory usage will increase until a client is connected"
    );

    debug!(
        ?json_log_path,
        debug = global_args.debug,
        "Tracing initialized"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::LogFilterSelection;
    use super::resolve_json_log_path;
    use super::select_log_filter;
    use crate::cli::global_args::GlobalArgs;

    fn test_global_args() -> GlobalArgs {
        GlobalArgs::default()
    }

    #[test]
    fn debug_conflicts_with_explicit_log_filter() {
        let args = GlobalArgs {
            debug: true,
            log_filter: Some("trace".to_owned()),
            ..test_global_args()
        };

        let error = select_log_filter(&args).expect_err("debug plus log-filter should fail");
        assert!(
            error
                .to_string()
                .contains("cannot specify log filter with --debug")
        );
    }

    #[test]
    fn explicit_log_filter_is_selected_for_cli_outputs() {
        let args = GlobalArgs {
            log_filter: Some("warn".to_owned()),
            ..test_global_args()
        };

        assert_eq!(
            select_log_filter(&args).expect("explicit filter should be accepted"),
            LogFilterSelection::Explicit("warn".to_owned())
        );
    }

    #[test]
    fn default_log_level_is_info_without_debug() {
        assert_eq!(
            select_log_filter(&test_global_args()).expect("default filter should be selected"),
            LogFilterSelection::Default(tracing::level_filters::LevelFilter::INFO)
        );
    }

    #[test]
    fn json_log_directory_path_gets_timestamped_filename() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let logs_dir = temp_dir.path().join("logs");
        std::fs::create_dir_all(&logs_dir).expect("logs dir should create");

        let path = resolve_json_log_path(logs_dir.to_str()).expect("json log path should resolve");
        assert_eq!(path.parent(), Some(logs_dir.as_path()));
        assert!(
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("log_") && name.ends_with(".ndjson"))
        );
    }
}
