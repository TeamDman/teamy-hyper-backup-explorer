# Teamy Hyper Backup Explorer

[![crates.io](https://img.shields.io/crates/v/teamy-hyper-backup-explorer.svg)](https://crates.io/crates/teamy-hyper-backup-explorer)
[![license](https://img.shields.io/crates/l/teamy-hyper-backup-explorer.svg)](https://crates.io/crates/teamy-hyper-backup-explorer)

![Teamy Hyper Backup Explorer demo](resources/main.png)

`teamy-hyper-backup-explorer` is a Rust CLI workbench for reverse engineering Synology Hyper Backup Explorer and building a native replacement.

The repository currently focuses on the shared CLI runtime, logging, profiler wiring, and the first read-only backup opening flow used to validate archive metadata against real backups.

## Current Command Surface

The bootstrap command surface exposes:

- `open <path-to-SynologyHyperBackup.bkpi>`: open a backup in a read-only session with `status`, `pwd`, `ls`, `cd`, `copy`, `help`, `exit`, and `quit`
- `home show`: print the resolved application home directory
- `home open`: open the application home directory in the platform file manager
- `cache show`: print the resolved cache directory
- `cache open`: open the cache directory in the platform file manager
- `cache clean`: remove the contents of the cache directory

## Example Usage

Inspect the current CLI surface:

```powershell
cargo run -- --help
```

Open a backup and inspect the currently implemented status view:

```powershell
cargo run -- open "J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi"
```

Drive the first session commands non-interactively from stdin:

```powershell
@("pwd", "ls", "cd video", "pwd", "ls", "cd 2017", "copy FHD3000.mov C:\temp\FHD3000.mov", "status", "exit") | cargo run -- open "J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi"
```

Show the resolved application home directory:

```powershell
cargo run -- home show
```

Show the resolved cache directory:

```powershell
cargo run -- cache show
```

Write structured logs to disk while still logging to stderr:

```powershell
cargo run -- --log-file .\logs cache show
```

## Environment Variables

The CLI currently recognizes these environment variables:

- `TEAMY_HYPER_BACKUP_EXPLORER_HOME_DIR`: overrides the resolved application home directory
- `TEAMY_HYPER_BACKUP_EXPLORER_CACHE_DIR`: overrides the resolved cache directory
- `RUST_LOG`: provides a tracing filter when `--log-filter` is not supplied

## Quality Gate

Run the standard validation flow with:

```powershell
./check-all.ps1
```

That script runs formatting, clippy, build, tests, and local tracey validation.

For Tracy profiling, run:

```powershell
./run-profiler.ps1 cache show
```

## Repository Layout

```text
. # Some files omitted
├── .config/tracey/config.styx # Local tracey specification wiring
├── build.rs # Adds exe resources and embeds git revision
├── Cargo.toml # Package metadata, dependencies, lint policy
├── check-all.ps1 # Formatting, linting, build, tests, tracey validation
├── docs/spec # Human-readable requirements for the repository and CLI
├── resources # Windows resources used by build.rs
├── src # Rust source code
├── tests # CLI roundtrip fuzz tests
└── update.ps1 # Convenience install helper
```
