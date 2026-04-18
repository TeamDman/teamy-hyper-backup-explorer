# Reverse Engineering Plan

This document captures the working plan for turning the current Rust CLI workbench into a read-only replacement for Synology Hyper Backup Explorer.

It is intentionally a plan, not a frozen spec. The order of work matters here because `copy` depends on correct archive discovery, metadata loading, version selection, and virtual filesystem traversal.

## Target Outcome

The end state we are building toward is:

- `teamy-hyper-backup-explorer open <path-to-SynologyHyperBackup.bkpi>` opens a backup in a REPL.
- The REPL supports at least `status`, `pwd`, `ls`, `cd`, and `copy`.
- The same REPL behavior is available through a programmatic session API so integration tests can drive it without a human terminal.
- Backup access is read-only by design. We never modify the backup while exploring or copying data out.

## First-Principles Constraints

The implementation order should follow these constraints:

- The core problem is archive reading, not terminal interaction. The parser and data model should exist independently of the CLI.
- The final UX is session-oriented. `status`, `pwd`, `ls`, `cd`, and `copy` all depend on shared open-backup state, so a session model should be a first-class concept.
- Read-only behavior should be structural, not accidental. The code should open backup files in read-only mode and avoid any APIs that imply mutation.
- We should implement from observed evidence first and inferred behavior second. The vendor app, help files, sample backup, and Procmon trace are our primary sources of truth.
- We should ship vertical slices. A reliable `status` backed by real metadata is more valuable than a large speculative parser.

## Resources We Already Have

- Procmon export of the vendor app opening a backup and copying data out:
  - `C:\Users\TeamD\Downloads\reverse\HyperBackupExplorer.exe.procmon.CSV`
- Installed vendor application and bundled help files:
  - `C:\Program Files\HyperBackupExplorer\HyperBackupExplorer.exe`
  - `C:\Program Files\HyperBackupExplorer\help\enu\hyperbackupexplorer.html`
- Sample backup target:
  - `J:\nas-ds418j_1.hbk\`
- Current Rust workbench repository:
  - `teamy-hyper-backup-explorer`

## Facts Confirmed So Far

From the sample backup and the reverse-engineering artifacts we already know:

- `J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi` exists but is zero bytes in this sample backup.
- `J:\nas-ds418j_1.hbk\Config\index_ver.json` currently contains `{"major":0,"minor":9,"sub_minor":0}`.
- `J:\nas-ds418j_1.hbk\Config\target_ver.json` currently contains `{"major":0,"minor":3,"sub_minor":0}`.
- `J:\nas-ds418j_1.hbk\Guard\local_bucket.db` and `J:\nas-ds418j_1.hbk\Guard\local_file.db` are SQLite databases.
- Both SQLite databases expose a `file_info` table with this schema:
  - `type`, `name`, `idx`, `mtime`, `size`, `crc`, `status`, `check_status`, `mtime_nsec`
- `local_file.db` already lists backup payload paths such as `Pool/bucketID.counter`, `Pool/file_pool/file_pool_map.db`, and `Config/candidate_chunk.db`.
- `Config\virtual_file.index\0.idx` and `Config\file_chunk1.index\0.idx` appear to use the same binary container family and begin with the same 4-byte magic: `70 53 A8 6E`.
- The vendor help says the user opens `SynologyHyperBackup.bkpi`, browses backup versions, and copies files or folders out.
- The vendor help also states that only items inside a shared folder can be copied and that a backup target currently receiving backup data cannot be browsed.
- The Procmon trace shows the vendor app walking `Config`, `Guard`, `file_chunk*.index`, and `virtual_file.index` during open, and opening files with read access. We have not yet observed a write into the backup during browsing.

## External Python Lead

A third-party Python extractor provided a useful hypothesis for how browse and copy likely work internally. Several parts of it are now validated against the sample backup.

Validated against the sample backup:

- `J:\nas-ds418j_1.hbk\Config\@Share\<share>\1.db` exists for each shared folder we inspected.
- A sample share database such as `J:\nas-ds418j_1.hbk\Config\@Share\video\1.db` contains the tables `file_system_list`, `setting`, and `version_list`.
- `version_list` contains columns including `name_id_v2`, `pname_id_v2`, `off_virtual_file`, `file_name`, `mtime_sec`, `mtime_nsec`, `size`, `mode`, `version_id`, `status`, and `middle_file_path`.
- `version_list` is populated in the sample backup; the `video` share database currently has 13,135 rows.
- `J:\nas-ds418j_1.hbk\Pool\chunk_index\0.idx` exists.
- `J:\nas-ds418j_1.hbk\_Syno_TaskConfig` exists.

Useful but not yet fully validated from that script:

- `virtual_file.index` records likely point to `file_chunk*.index` using `off_virtual_file` and fixed-width binary entries.
- `Pool\chunk_index\0.idx` likely maps chunk descriptors to `(bucket_id, bucket_index_offset)` pairs.
- Payload data likely lives under `Pool\0\0\*.index` and `Pool\0\0\*.bucket`.
- Encrypted backups may additionally require `Config\encKeys*`, `_Syno_TaskConfig`, and `Pool\vkey.db` along with AES, RSA, and LZ4 processing.

Not currently observed in this sample backup:

- `Config\encKeys*`
- `Pool\vkey.db`

That means the Python extractor is immediately useful as a map for Milestones 3 and 4, but we should still validate each binary assumption against the sample backup before encoding it into the Rust implementation.

## Recommended Initial Shape

We should prefer `open` plus a scriptable session core over building a standalone `backup status` command first.

Recommended approach:

- Build a `src/hyper/` library layer that can open and inspect a backup without any terminal dependencies.
- Build a session type on top of that library that owns current backup, current version, and current working directory.
- Make `src/cli/open/` a thin wrapper that starts an interactive REPL over the same session type.
- Implement `status` first as a session command.
- If we want a non-interactive convenience command later, make it a thin adapter over the same session logic rather than a separate code path.

Why this order is better:

- It matches the final product shape.
- It keeps tests simple because they can drive the same session engine as the interactive REPL.
- It avoids painting us into a corner with one-off CLI plumbing that does not help `pwd`, `ls`, `cd`, and `copy`.

## Proposed Module Layout

The new archive-reading code should live under `src/hyper/`.

Suggested internal layout:

- `src/hyper/mod.rs`
  - Top-level exports and shared types.
- `src/hyper/archive.rs`
  - Resolve a `.bkpi` path into a backup root and validate required layout.
- `src/hyper/metadata.rs`
  - Read small text metadata files such as `index_ver.json`, `target_ver.json`, and `Guard/config.json`.
- `src/hyper/sqlite.rs`
  - Read-only helpers for `local_bucket.db` and `local_file.db`.
- `src/hyper/index.rs`
  - Binary parsing for `virtual_file.index` and `file_chunk*.index`.
- `src/hyper/version.rs`
  - Model backup versions and switching between them.
- `src/hyper/vfs.rs`
  - Build the virtual filesystem view that powers `pwd`, `ls`, and `cd`.
- `src/hyper/extract.rs`
  - Copy file content out of the backup using read-only source handles.
- `src/hyper/session.rs`
  - Programmatic REPL/session engine that accepts commands and returns deterministic output structures.

CLI integration should follow the repository rule from `AGENTS.md`: each subcommand gets its own directory module, so interactive entrypoints should be added under `src/cli/open/` or another dedicated command-group directory rather than as a monolithic file.

## Milestones

### Milestone 0: Archive Recon and Contracts

Goal:
Establish what is known, what is unknown, and which files are authoritative.

Tasks:

- Keep documenting facts from Procmon, vendor help, SQLite schemas, and sample files.
- Inspect `Guard/config.json`, `local_bucket.db`, `local_file.db`, and the index shard headers.
- Determine which metadata can power an initial `status` output without parsing the full binary index format.

Exit criteria:

- We can explain which files are needed to open a backup read-only.
- We have a minimal `status` data contract with fields backed by real sample data.

### Milestone 1: Read-Only Open and Status

Goal:
Open a backup from `.bkpi`, validate structure, and expose a stable status object.

Tasks:

- Implement backup-root resolution from the `.bkpi` path.
- Validate that expected directories and files exist.
- Parse the small text metadata files.
- Read summary information from the SQLite metadata tables.
- Return a structured `BackupStatus` value rather than formatting strings inside low-level code.

Exit criteria:

- We can open `J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi` successfully in read-only mode.
- A programmatic status API exists.
- The first `status` command can render information from real backup metadata.

### Milestone 2: Scriptable Session Core and REPL Shell

Goal:
Create the session engine that both tests and the interactive REPL will use.

Tasks:

- Introduce a session type that owns the opened backup, selected version, and current path.
- Define deterministic command input and output types for `status`, `pwd`, `ls`, and `cd`.
- Add an interactive `open` command that runs a line-oriented REPL.
- Add a non-interactive execution path for tests, such as feeding commands from stdin or calling `Session::run_line` directly.

Exit criteria:

- We can launch `open <bkpi>` and run `status` in the REPL.
- Integration tests can run session commands without requiring a real TTY.

Current status:

- `open` now exists and is scriptable.
- The session currently supports `status`, `pwd`, `ls`, `cd`, `copy`, `help`, `exit`, and `quit`.
- `pwd`, `ls`, and `cd` currently use the share databases under `Config\@Share\<share>\1.db` with the latest `version_id` as the default snapshot.
- Regular `0x89` virtual-file records can now be copied out by following `virtual_file.index -> file_chunk*.index -> Pool\chunk_index -> Pool\0\0\*.index/*.bucket`.
- Copy currently assumes untransformed chunks where `chunk_size == original_size`; compressed or encrypted chunk transforms are not yet implemented.

### Milestone 3: Versioned Virtual Filesystem Navigation

Goal:
Support directory navigation against actual backup contents.

Tasks:

- Map version metadata into a selectable version view.
- Read `Config\@Share\<share>\1.db` and model `version_list` records as the primary directory-entry source.
- Parse enough of `virtual_file.index` to enumerate directories and files.
- Define path resolution rules for absolute and relative paths.
- Implement `pwd`, `ls`, and `cd` against the resolved VFS model.

Exit criteria:

- We can navigate the sample backup deterministically.
- `ls` and `cd` operate on actual backup structure, not placeholder data.

### Milestone 4: Copy-Out Extraction

Goal:
Copy files from the backup to a destination outside the backup.

Tasks:

- Determine how virtual files map to file-chunk indexes and pool data.
- Parse `Pool\chunk_index\0.idx` and the pool bucket/index layout under `Pool\0\0`.
- Implement read-only streaming from the backup into a destination path.
- Detect whether the backup is encrypted and branch between plain and encrypted extraction paths.
- Enforce safety checks so the destination is outside the backup root.
- Decide overwrite behavior explicitly rather than implicitly.

Exit criteria:

- `copy` can extract a real file from the sample backup.
- The implementation never writes into the backup root.

### Milestone 5: Fixtures, Tests, and Hardening

Goal:
Make the implementation reliable and maintainable.

Tasks:

- Add unit tests for path resolution, metadata parsing, and index parsing.
- Add session transcript tests for `status`, `pwd`, `ls`, `cd`, and `copy`.
- Gate real-backup integration tests behind an ignored test or environment variable because `J:` is machine-local.
- Later, add a minimal synthetic fixture writer so tests do not depend entirely on the real backup.

Exit criteria:

- Core archive parsing is covered by deterministic tests.
- Session behavior is tested without human interaction.

## What `status` Should Probably Report First

The first `status` implementation should stay conservative and use only fields that are already grounded in real artifacts.

Suggested first fields:

- Backup root path
- `.bkpi` path used to open the backup
- Detected `index_ver.json` version
- Detected `target_ver.json` version
- Presence and sizes of `local_bucket.db`, `local_file.db`, `virtual_file.index`, and `file_chunk*.index`
- Counts or summaries derived from SQLite metadata where easy to compute read-only
- Any lock or state flags that can be derived from `Guard/config.json`

This gives us a useful first command without pretending we already understand the full binary index format.

## Testing Strategy

- Keep the archive parser pure and deterministic where possible.
- Test the session engine directly rather than only testing terminal text.
- Use the real backup for exploratory and ignored integration tests.
- Treat synthetic fixtures as a later accelerator, not a prerequisite for the first working slices.

## Known Unknowns

These are the main reverse-engineering questions still open:

- What exact role does the zero-byte `.bkpi` file play beyond being a vendor entrypoint marker?
- How do the `file_info.idx` values in SQLite relate to the binary index shards?
- How are backup versions encoded and selected?
- How do we map virtual files to chunk locations in `Pool/`?
- How are directories, permissions, symlinks, and shared-folder boundaries represented?
- How should we detect and report a backup that is currently being written to?

## Immediate Next Slice

The next implementation pass should be intentionally narrow:

1. Add `src/hyper/` with a read-only backup opener and metadata loader.
2. Parse and expose a `BackupStatus` struct using only the confirmed text and SQLite metadata.
3. Add an `open` command wrapper that can create a session, even if the first REPL only supports `status` and `exit`.
4. Add tests for backup-root resolution from `.bkpi` and for the first programmatic status path.

That slice gets us from pure planning into a real, testable archive API without committing to the full extraction path too early.

## Next Slice After That

The next implementation pass after the current session shell is:

1. Keep using the `Config\@Share\<share>\1.db` databases as the source of directory structure.
2. Extend the current copy path to support the alternate small-file virtual-file format and any transformed chunks.
3. Detect and handle compression and encryption when `chunk_size != original_size` or descriptor flags require it.
4. Add directory copy and more ergonomic REPL argument handling.