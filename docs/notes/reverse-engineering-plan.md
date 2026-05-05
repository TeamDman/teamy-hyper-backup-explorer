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

## Runtime Debugging Resources Now Available

The next reverse-engineering slice is no longer limited to static analysis. A local x64dbg toolchain is now present.

Confirmed local assets:

- runnable x64dbg snapshot distribution:
  - `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x32\x32dbg.exe`
  - `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x64\`
- additional packaged debugger releases:
  - `G:\Programming\debugger\release32-0.6.1-green_pepe`
  - `G:\Programming\debugger\release64-0.6.1-green_pepe`
- local source checkout for x64dbg itself:
  - `G:\Programming\Repos\x64dbg`
- local source checkout for the automation plugin:
  - `G:\Programming\Repos\x64dbg-automate`
- local source checkout for the higher-level x64dbg skills package:
  - `G:\Programming\Repos\x64dbg-skills`
- local source checkout for an x64dbg MCP bridge plugin/server:
  - `G:\Programming\debugger\x64dbgmcp`

Important interpretation:

- the `green_pepe` folders are debugger distributions, not the automation/MCP plugin itself,
- the automation/plugin side lives in `x64dbg-automate`, which builds debugger plugins such as `.dp32` / `.dp64`, and
- `x64dbgmcp` is a separate x64dbg MCP bridge project, not the same thing as `x64dbg-automate`,
- `x64dbgmcp` explicitly supports both x32dbg and x64dbg and can build both `dp32` and `dp64` plugins,
- because `HyperBackupExplorer.exe` is a 32-bit target, the immediate runtime-debug path should use `x32dbg.exe` and the 32-bit plugin build when automation is needed.

Operational implication:

- we now have a credible local route for live breakpoint and watchpoint work on the vendor EXE through `x32dbg`,
- Ghidra should now be treated as a static-analysis-only tool for this project rather than part of the live debugger plan,
- the next runtime-debug task should treat plain x32dbg as the baseline path,
- `x64dbgmcp` is now the most directly relevant local candidate for an MCP-backed x32dbg workflow, and
- `x64dbg-automate` remains useful as a lower-level automation/plugin option rather than the only automation path.

Build-shape facts confirmed from `x64dbgmcp`:

- the project is a CMake-based x64dbg plugin build named `MCPx64dbg`,
- it supports a superbuild target that produces both 32-bit and 64-bit plugins,
- the 32-bit build emits a `.dp32` plugin suitable for `x32dbg`,
- it can auto-download the pinned x64dbg plugin SDK when configured with `-DX64DBG_DOWNLOAD_SDK=ON`, and
- its README expects a companion Python MCP server script from `src/` plus `pip install mcp requests` on the host side.

Local validation completed on 2026-05-03:

- `x64dbgmcp` configured successfully for Win32 with `-DBUILD_BOTH_ARCHES=OFF -DX64DBG_DOWNLOAD_SDK=ON`,
- the repo needed a small bootstrap fix so CMake creates `deps/` before extracting the downloaded plugin SDK,
- `cmake --build build32 --config Release` succeeded and produced `G:\Programming\debugger\x64dbgmcp\build32\Release\MCPx64dbg.dp32`,
- that `MCPx64dbg.dp32` build has already been copied into `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x32\plugins\MCPx64dbg.dp32`,
- the Python side already imports cleanly in the current environment, and
- the plugin defaults to a loopback HTTP server on `http://127.0.0.1:8888/`, which matches the Python wrapper default,
- the VS Code MCP configuration now points `x64dbg-mcp` at `G:\Programming\debugger\x64dbgmcp\src\x64dbg.py serve`,
- the `x64dbg-mcp` tool surface is live in the current workspace,
- `x32dbg` has successfully launched `HyperBackupExplorer.exe` through the MCP bridge, and
- register and thread inspection through the MCP bridge already works against the live target,
- a real attach-to-running-process workflow now works reliably enough for live extract observation, and
- the first runtime pass has already reached `0x005778C0`, `0x00576080`, and `0x0060D650` during the failing JPG extract path.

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

## Current Reverse-Engineering Slice

The highest-value active blocker is no longer general bucket parsing. It is the missing live `compression_type` / `cType` population used by the vendor during transformed-chunk restore.

What is already established:

- `bucket_index_adapter_get_compression_type` reaches `file_index_get_current_record_compression_type`,
- that accessor checks a live metadata flag at `+0x8C` and then dereferences a byte pointer at `+0xB0`,
- several nearby static candidates have now been ruled out as the concrete writer for those fields, and
- the Rust-side preview failure for the real `0x2A` JPG remains blocked on this exact live metadata path.

### Runtime Observation Plan

Goal:
Catch the exact runtime write or live value for the vendor's current-record `cType` while reproducing the failing preview.

Tooling boundary for this slice:

- use Ghidra MCP only for static disassembly, naming, and control-flow/data-layout recovery,
- use `x32dbg` for all live execution, breakpoints, watchpoints, and process-state inspection, and
- use `x64dbgmcp` as the MCP bridge that drives `x32dbg` when we want scripted debugger interaction.

Latest runtime facts from the first successful extract pass:

- the getter path was hit live in this order: `0x005778C0 -> 0x00576080 -> 0x0060D650`,
- single-step execution inside `0x0060D650` confirmed the vendor still does `DWORD [ECX+0x8C]`, then `DWORD [ECX+0xB0]`, then `BYTE[[ECX+0xB0]]`,
- the first two observed getter hits in the failing JPG extract both produced a dereferenced byte value of `0x00`, and
- hardware write watchpoints later showed that `FUN_0056ad00` actively clears the same metadata block before later state is installed.

Preferred local tool:

- `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x32\x32dbg.exe`

Preferred bridge options, in order:

1. plain manual x32dbg breakpoints/watchpoints,
2. `x64dbgmcp` if we want MCP-driven debugger control for the same x32 target,
3. `x64dbg-automate` if we want a lower-level RPC/plugin workflow instead.

Immediate MCP bring-up steps now that `x64dbgmcp` is built:

1. launch `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x32\x32dbg.exe`,
2. confirm the plugin loads by checking the x32dbg log for `x64dbg HTTP Server started on port 8888`,
3. if needed, verify `http://127.0.0.1:8888/` responds while x32dbg is running,
4. run `py -3 G:\Programming\debugger\x64dbgmcp\src\x64dbg.py --x64dbg-url http://127.0.0.1:8888/ <tool> ...` or use the same script as the MCP server entrypoint, and
5. use that live connection to drive the existing breakpoint/watchpoint plan for the failing `0x2A` preview sample.

Initial breakpoint targets in `HyperBackupExplorer.exe`:

- `bucket_index_adapter_read_record` at `0x005778C0`
- `bucket_index_adapter_get_compression_type` at `0x00576080`
- `file_index_get_current_record_compression_type` at `0x0060D650`

Concrete runtime objective:

1. break while reproducing preview for `/mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg`,
2. capture the live adapter object pointer from `ECX`,
3. inspect `DWORD [ECX + 0x8C]`, `DWORD [ECX + 0xB0]`, and `BYTE [[ECX + 0xB0]]` when valid,
4. set hardware write breakpoints on `ECX + 0x8C` and `ECX + 0xB0`, and
5. identify the first instruction and call stack that populate those fields for the failing sample.

Refined next runtime objective after the first live pass:

1. treat `FUN_0056ad00` and the `0x00569CDE` reset-side site as known metadata reset paths rather than the final answer,
2. do not stop broad-brush on every getter hit unless the dereferenced byte changes from `0x00`,
3. prefer a write watchpoint only on the live `+0xB0` field after reset, or a breakpoint higher in the `0x56B08B -> 0x57682C -> 0x527EC7 -> 0x52875C -> 0x587579` chain,
4. catch the first post-reset nonzero installation into `+0xB0`, if it exists for this failing file, and
5. only then map that producer back into Rust-side metadata extraction.

Exit criteria for this slice:

- we know the actual runtime `cType` byte for the failing `0x2A` sample, or
- we identify the exact writer that populates the live `+0x8C` / `+0xB0` metadata fields.

Why this slice now comes first:

- static RE has already ruled out another layer of obvious parser and wrapper candidates,
- the x32dbg distribution is now locally available,
- the dedicated local x64dbg MCP bridge is now built, installed, and already attached to a live `HyperBackupExplorer.exe` session,
- Ghidra is no longer part of the live-debugger decision tree for this effort,
- the first real runtime pass has already confirmed both the getter access pattern and the reset helper for the same metadata block,
- and getting the runtime write site is the shortest path from current uncertainty to a Rust-side fix that stops guessing from coarse descriptor flags.