Annicuration Project Implementation Progress

Current goal: make `teamy-hyper-backup-explorer` usable as a project-based curation cockpit for Synology Hyper Backup anniversary photo review.

Key accepted design decisions:
- First production slice stays in `teamy-hyper-backup-explorer`; Teamy-Studio can consume project outputs/events later.
- GUI opens a local project directory first. APP_HOME stores recent project paths only; project config stores backup history and settings.
- Project paths and `.bkpi` source paths are canonicalized.
- Source of truth is `events.ndjson`; malformed event lines bail project open.
- Event writer supports write-and-flush for one event and scoped ordered append with one flush.
- Indications are case-preserving, case-insensitive, valid Windows path segments. Spaces are allowed.
- Default indication presets are `keep`, `skip`, `maybe`; default decompress indications are `keep`.
- Left-click indication applies; right-click indication negates. No automatic negation between indications.
- Projection identity is backup-agnostic: virtual path + indication. Events record canonical `source_bkpi_path` as context.
- Decompression output path is `{project}/indicated/{indication}/{escaped virtual path}`.
- Virtual path components are escaped/sanitized for filesystem output.
- Decompressed files are duplicated per decompressing indication tree.
- No selection, deselection, or preview events in v1.
- `ensure_decompressed` is separate from indication changes and records `bytes_copied`, with `0` meaning already existed.
- Decompression queue is visible, async, never blocks the UI thread. It uses `tokio::task::JoinSet` plus a semaphore-style concurrency limit controlled by the queue UI.
- Queue is transient. Reconciliation evaluates events + filesystem, enqueuing missing outputs that are not already queued/running.
- Reconciliation wakes on relevant event notifications and manual Sync, not every frame.
- Preview cache remains in-memory LRU with configurable byte limit; no project cache directory.
- Multi-selection preview is a whole-canvas pan/zoom grid. Right-clicking a preview tile deselects it without emitting events.

Implementation log:
- Started implementation pass.
- Added `src/annicuration` project/event foundation:
	- project config creation/opening with canonical project paths
	- APP_HOME recent project file helpers
	- canonical `.bkpi` source path recording
	- serde NDJSON event model and append-only event writer
	- scoped event write API with one flush at scope end
	- indication validation, case-insensitive projection, and virtual path output escaping
	- missing decompression reconciliation request derivation
	- transient queue projection for missing output requests
- Fixed existing lint blockers surfaced by validation in `build.rs`, `src/ui/app.rs`, `src/ui/behavior.rs`, `src/ui/preview.rs`, and `src/cli/ui/ui_cli.rs`.
- `./check-all.ps1` passed after the project/event foundation slice.
- Made the native UI project-aware:
	- `ui` command can start without a `.bkpi` path.
	- startup screen opens/creates project folders and shows APP_HOME recent projects.
	- project screen opens `.bkpi` files and shows project-local recent backups.
	- successful project open/create updates APP_HOME recents.
	- successful backup open canonicalizes and records `backup_opened` every time, including auto-open of `last_active_backup`.
	- existing explorer tree/preview panes appear once both project and backup are active.
- `./check-all.ps1` passed after the project-aware GUI slice.
- Added indication controls to the preview workspace:
	- buttons come from project `indication_presets`
	- left-click applies and right-click negates
	- action applies to all selected file entries and emits one `indication_changed` event per file
	- button styling reflects aggregate selected-file state: applied, negated, mixed, or none
	- inspector shows latest projected indications for the most recent selection
- `./check-all.ps1` passed after the indication UI slice.
- Added async visible decompression queue:
	- project module can derive missing `ensure_decompressed` requests from active indications and filesystem state
	- project module can ensure output files under `indicated/{indication}/{escaped virtual path}` with `bytes_copied = 0` for already-existing files
	- extraction queue pane has manual Sync, pause/resume, concurrency slider, pending/running/recent result views, and pending job dequeue buttons
	- app spawns blocking decompression workers through `tokio::task::JoinSet` up to the configured UI concurrency limit
	- successful workers append `ensure_decompressed`; failed workers append `ensure_decompressed_failed`
	- indication changes wake reconciliation immediately
- `./check-all.ps1` passed after the decompression queue slice.
- Removed dead `manifests/` and `logs/` project scaffolding so new projects now create only the directories the current implementation actually uses.
