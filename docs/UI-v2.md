# UI Subcommand Plan

## Goal

Add a `ui` subcommand to Teamy Hyper Backup Explorer that opens a native Windows `egui` application built with `egui_tiles`. The UI should let the user inspect the backup's virtual file tree, manage one or more output destinations, drag files from the backup tree into an extraction queue, and monitor extraction progress with throughput and ETA metrics.

This plan is intended to be resumable. Each task should leave the project in a better, testable state even if later tasks are not yet complete.

## Constraints And Assumptions

- Assume Windows everywhere. Do not add `cfg(windows)` branching for the UI feature work.
- Follow the repository CLI layout convention: each subcommand gets its own directory module, and the implementation lives in a `*_cli.rs` file re-exported from `mod.rs`.
- Reuse the existing backup primitives instead of bypassing them: `BackupArchive::open`, `list_directory`, `resolve_entry`, and `copy_virtual_file` are the current stable building blocks.
- Keep the existing `open` subcommand as the read-only REPL. The `ui` subcommand is a sibling entrypoint, not a replacement.
- Prefer incremental capability over a large one-shot implementation. Each phase below should compile and be manually testable before moving on.
- Treat Tracey specification and mapping work as part of the feature, not post-feature cleanup. A phase is not complete until the relevant requirements and implementation references have been updated.

## Product Requirements

### Entry And Startup

- Running `teamy-hyper-backup-explorer ui <path-to-SynologyHyperBackup.bkpi>` opens the GUI directly.
- The backup path should be provided as a command-line argument, similar to the `open` subcommand.
- Startup should validate the backup early and show a clear error if the `.bkpi` path is invalid.
- The UI should clearly indicate which backup root is open.

### Layout And Main Panes

- Use `egui_tiles` for the workspace layout.
- Include a tile for the backup file tree.
- Include a tile for output directories.
- Include a tile for the extraction queue.
- Include a tile for job progress and status details if queue details become too dense for a single pane.
- Start with a simple default layout, but choose pane boundaries that can grow into tabbed or rearrangeable tiles later.

### Backup Tree Behavior

- Show the virtual backup hierarchy, rooted at `/`.
- Expand directories lazily rather than preloading the full tree.
- Display enough metadata to distinguish directories from files.
- Support selecting a node and dragging files from the tree into an output destination.
- Do not require drag-and-drop as the only interaction path; keep room for a fallback action such as a context menu or button if drag handling proves awkward.

### Output Destination Behavior

- Allow the user to manage one or more output directories in the UI.
- Each output directory should be visible as a drop target.
- Dropping a file onto an output directory should enqueue an extraction job with a clear source virtual path and destination filesystem path.
- The UI should prevent obviously unsafe destinations, especially anything inside the backup root.

### Queue And Progress Behavior

- The queue should show pending, active, completed, and failed work.
- Each queued item should record at minimum:
  - source virtual path
  - destination path
  - current state
  - bytes copied so far
  - total bytes if known
  - start time and most recent progress timestamp
- The UI should display:
  - bytes per second
  - items per second where meaningful
  - ETA derived from bytes per second
  - ETA derived from items per second when that signal is meaningful
- Failed jobs should preserve the error message for inspection.
- Users should be able to remove completed or failed jobs from the visible queue without affecting history needed for debugging logs.

### Specification Coverage

- Every new requirement introduced by this UI work must be represented in the local Tracey specs.
- The working target is full implementation coverage in Tracey for the tracked specs, not just partial coverage for the new UI files.
- When existing implementation is intentional but not yet specified, add the missing requirement instead of leaving the behavior unmapped.
- When existing implementation is accidental or too vague to promise, tighten or remove it instead of gaming the mapping.
- Use Tracey queries continuously during implementation so the plan, the specs, and the code stay aligned.

## Architectural Direction

### CLI Integration

Create a new `src/cli/ui/` module mirroring the existing subcommand structure.

Expected shape:

- `src/cli/ui/mod.rs`
- `src/cli/ui/ui_cli.rs`
- `src/cli/mod.rs` updated to export `ui`, parse `UiArgs`, and dispatch `Command::Ui`

`UiArgs` should include the `.bkpi` path as a positional argument. If future UI options are needed, add them here rather than leaking them into global args.

### GUI Integration

Add a dedicated GUI module in this repository instead of coupling the CLI subcommand directly to `eframe` details.

Suggested shape:

- `src/ui/mod.rs`
- `src/ui/app.rs`
- `src/ui/behavior.rs`
- `src/ui/state.rs`
- `src/ui/panes/`
- `src/ui/queue.rs`

The `ui` CLI subcommand should do only argument validation, GUI startup, and high-level error handling. Pane rendering, app state, and background work orchestration should live under `src/ui/`.

### Data Flow

Separate the UI into three layers:

1. Read-only backup model
   - wraps `BackupArchive`
   - resolves lazy directory expansion
   - exposes selected-node metadata needed by panes

2. Queue and worker model
   - owns extraction jobs
   - runs file copies off the UI thread
   - publishes progress snapshots back to UI state

3. Presentation state
   - selection, expanded tree nodes, drag state, filters, transient notifications, and pane-local UI state

This separation matters because the current extraction path is synchronous and file-oriented. The UI will need background execution plus explicit progress reporting.

### Progress Reporting Gap

The current `copy_virtual_file` API returns only when the copy is finished. That is sufficient for the CLI REPL but not for the UI queue.

Plan on introducing a lower-level extraction API that can report progress incrementally. A likely direction is:

- extract into a writer while emitting progress events per chunk written
- surface total expected bytes from the resolved virtual file entry
- keep `copy_virtual_file` as a convenience wrapper around the progress-capable implementation

This should be treated as core backend work, not a UI-only hack.

### Tracey Specification Strategy

Current observed baseline from `tracey query status` before starting the UI work:

- `teamy-hyper-backup-explorer-cli/rust`: 0 of 21 requirements covered
- `teamy-hyper-backup-explorer-tool-standards/rust`: 0 of 11 requirements covered
- `teamy-hyper-backup-explorer-publishing-standards/repo`: 1 of 8 requirements covered

That baseline means the repository already has broad Tracey coverage debt outside the UI feature itself. The UI plan therefore needs two parallel outcomes:

1. add UI requirements to Tracey before or alongside implementation
2. reduce existing unmapped and uncovered implementation so the repository can converge on full implementation coverage overall

The UI behaviors should live in their own dedicated Tracey spec. Concretely:

- keep the existing CLI product spec focused on the non-UI command surface
- track UI behavior in `docs/spec/product/ui.md`
- register a separate UI spec entry in `.config/tracey/config.styx`

Keep the requirement naming stable and map implementation as the code lands instead of deferring all annotation work to the end.

### Per-Phase Tracey Workflow

For every phase below, follow this workflow:

1. update the relevant Tracey spec rules first when the phase introduces or clarifies behavior
2. implement the code for that slice
3. add implementation references in the touched source files, tests, and docs
4. run `tracey query status` to see whether overall implementation coverage moved forward
5. run `tracey query uncovered` to find rules that still lack implementation references
6. run `tracey query unmapped` and `tracey query unmapped --path <touched-path>` to find implementation units that still lack Tracey references
7. run `tracey query validate --deny warnings` to ensure the config and references remain valid

Use `tracey query untested` as a follow-up report for verification coverage, but prioritize implementation coverage first until the repository is no longer largely unmapped.

## Phased Task Breakdown

## Phase 0: Establish Tracey Coverage Scaffolding

Objective: make Tracey capable of tracking the UI work and start burning down the existing coverage debt that would otherwise hide progress.

Tasks:

- Update `.config/tracey/config.styx` so UI requirements are included in the tracked product specs.
- Add and maintain `docs/spec/product/ui.md` as the dedicated Tracey spec for UI behavior.
- Record the baseline with `tracey query status` before changing code.
- Use `tracey query uncovered` to enumerate missing implementation references for the currently defined rules.
- Use `tracey query unmapped` to identify already-written implementation that still has no Tracey mapping.
- Add the first wave of implementation references for the existing command surface and adjacent touched code so the UI work does not sit on top of a totally unmapped product area.
- Keep `tracey query validate --deny warnings` clean while the spec wiring is being changed.

Definition of done:

- UI requirements are visible to Tracey.
- The Tracey baseline is known and the repository has an explicit path for reducing uncovered and unmapped implementation during the UI work.

## Phase 1: Establish The `ui` Subcommand Skeleton

Objective: make `teamy-hyper-backup-explorer ui <bkpi>` parse and launch a minimal native window.

Tasks:

- Add the GUI dependencies to `Cargo.toml`.
  - likely `eframe`
  - likely `egui_tiles`
  - optional toast or small utility crates only if actually needed
- Add `src/ui/mod.rs` with a `run_ui` entrypoint.
- Add `src/cli/ui/mod.rs` and `src/cli/ui/ui_cli.rs`.
- Extend [src/cli/mod.rs](/g:/Programming/Repos/teamy-hyper-backup-explorer/src/cli/mod.rs) to register the new subcommand and dispatch it.
- Parse the `.bkpi` path positionally in `UiArgs`.
- Validate the archive using `BackupArchive::open` or `Session::open` before trying to create the full UI state.
- Start `eframe::run_native` with a placeholder app that shows the backup path and basic status.
- Add Tracey implementation references for the new UI command surface as soon as the command parses and launches.

Definition of done:

- `cargo run -- ui <fixture.bkpi>` opens a window.
- Invalid paths fail fast with a useful error.
- Existing commands still parse and run.

## Phase 2: Create The Core UI State And Default Tile Layout

Objective: replace the placeholder window with a stable `egui_tiles` application shell.

Tasks:

- Define the app struct and central UI state.
- Define pane identifiers and titles in a behavior module.
- Create a default tile tree with at least:
  - backup tree pane
  - output directories pane
  - extraction queue pane
  - status or inspector pane
- Add a top bar with backup path display and a refresh action placeholder.
- Decide whether layout persistence is needed immediately or deferred.
  - if deferred, keep pane keys stable so persistence can be added later without churn

Definition of done:

- The UI opens with multiple panes in a predictable layout.
- Pane rendering code is separated from the `eframe::App` update loop.
- No extraction work runs yet.

## Phase 3: Build A Lazy Virtual File Tree Model

Objective: render the backup contents as a lazily expandable tree rooted at `/`.

Tasks:

- Create a tree node model keyed by `VirtualPath`.
- Represent node load states explicitly: unloaded, loading, loaded, failed.
- Implement child loading with `BackupArchive::list_directory` on demand when a directory is expanded.
- Cache loaded directory entries so collapsing and reopening a node does not always hit disk again.
- Add selection state so other panes can inspect the currently selected virtual path.
- Display file versus directory state clearly and show size where available.
- Ensure ASCII case-insensitive ambiguity errors are surfaced clearly because the backend can reject ambiguous matches.

Definition of done:

- The user can browse from `/` down into nested directories.
- Expansion is lazy.
- Error states for a node are visible instead of silently disappearing.

## Phase 4: Add Output Directory Management

Objective: let the user define and view extraction destinations before queueing work.

Tasks:

- Add UI state for a list of output roots.
- Provide add, remove, rename label, and browse or text-entry interactions for output directories.
- Normalize and validate destination paths.
- Reject destinations inside the backup root.
- Show each output directory as a visible card or row that can become a drag target.
- Decide whether paths should persist between launches.
  - if yes, reuse the existing app-home pattern for storing small UI state

Definition of done:

- The user can create at least one valid output destination from the GUI.
- Invalid destinations are rejected with a clear message.

## Phase 5: Add Queue Data Structures And Manual Enqueue

Objective: prove the extraction workflow before investing in drag-and-drop.

Tasks:

- Define a queue item model with stable job identifiers.
- Track per-job lifecycle states: pending, running, completed, failed, canceled if supported.
- Implement a manual enqueue action from the selected file to the selected output directory.
- Resolve the final destination path deterministically.
  - start with preserving the source file name
  - decide later whether to preserve full relative virtual paths under the output root
- Block enqueueing directories until directory extraction semantics are designed.
- Render queue items with the core fields and timestamps.

Definition of done:

- A user can select a file, choose an output root, and add a queue item.
- The queue pane reflects job state changes even if execution is still mocked or sequential.

## Phase 6: Refactor Extraction For Progress Events

Objective: make the backend capable of incremental progress updates.

Tasks:

- Introduce a lower-level extraction function beneath `copy_virtual_file`.
- Emit progress events after each chunk write or meaningful write batch.
- Report total bytes expected from the virtual file entry.
- Preserve the current safety guard that refuses writes into the backup root.
- Keep the existing public `copy_virtual_file` behavior working by implementing it in terms of the new lower-level API.
- Add unit tests around progress-capable extraction on the existing fixture set.

Definition of done:

- Backend extraction can stream progress snapshots while writing a file.
- Existing non-UI copy flows remain correct.

## Phase 7: Run Extraction Jobs Off The UI Thread

Objective: make queued jobs actually execute without freezing the GUI.

Tasks:

- Choose a worker strategy.
  - simplest option: background thread plus message passing
  - acceptable option: Tokio tasks if they are isolated from the UI thread cleanly
- Build a job runner that receives pending jobs and emits progress/state updates.
- Ensure the backup archive handle or the data needed to reopen it is owned safely by the worker.
  - `BackupArchive` is cloneable and path-based, which should make worker setup straightforward
- Update the queue pane reactively from worker messages.
- Preserve the final success path returned by extraction.
- Preserve full error text for failed jobs.

Definition of done:

- Multiple queued files can run without blocking frame updates.
- Progress and failures appear in the queue UI.

## Phase 8: Compute Throughput And ETA Metrics

Objective: expose meaningful progress numbers instead of raw counters only.

Tasks:

- Capture per-job start time, last update time, bytes written, and bytes total.
- Derive bytes per second using elapsed duration and smoothing if raw instantaneous values are too noisy.
- Derive item completion rate for the whole queue and for batch scenarios.
- Show ETA based on bytes remaining.
- If item-rate ETA is misleading for single-file jobs, limit it to aggregate queue views instead of forcing it per row.
- Make stalled jobs visually obvious.

Definition of done:

- Active jobs show bytes per second and a usable ETA.
- Queue-level summary shows aggregate throughput and remaining work.

## Phase 9: Add Drag-And-Drop From Tree To Output Destinations

Objective: support the intended primary interaction model.

Tasks:

- Implement drag state for file nodes in the tree.
- Mark output directory widgets as drop targets.
- On drop, enqueue a job with the selected source file and destination root.
- Prevent directory drops unless recursive extraction behavior has been implemented.
- Preserve a non-drag fallback action so the feature remains usable if drag handling is finicky.
- Test edge cases such as dropping the same file repeatedly, dropping onto an invalid destination, and dropping while a queue is already active.

Definition of done:

- A file can be dragged from the backup tree and dropped onto an output destination to create a queue item.
- The manual enqueue path still works.

## Phase 10: Harden, Test, And Document

Objective: make the feature maintainable and safe to continue building on.

Tasks:

- Add CLI argument roundtrip coverage for the new `ui` subcommand alongside [tests/cli_fuzzing.rs](/g:/Programming/Repos/teamy-hyper-backup-explorer/tests/cli_fuzzing.rs).
- Add targeted tests for the extraction-progress backend changes near [tests/open_session.rs](/g:/Programming/Repos/teamy-hyper-backup-explorer/tests/open_session.rs).
- Add manual test cases for:
  - invalid `.bkpi` path
  - empty queue
  - invalid output directory
  - successful extraction
  - duplicate enqueue
  - extraction failure propagation
- Update `README.md` with UI usage once the command is usable.
- Add a short troubleshooting section for common UI failures such as invalid backup path or destination path refusal.
- Run the Tracey status, uncovered, unmapped, and validate queries as part of final hardening for the UI slice so the UI spec and implementation do not drift before broader repo cleanup.

Definition of done:

- The UI subcommand is documented.
- The backend changes are covered by tests.
- The feature can be resumed by reading this document and following the next incomplete phase.

## Phase 11: Drive Repository Tracey Coverage To Full Implementation Coverage

Objective: close the broader Tracey gaps outside the immediate UI code until the repository is no longer carrying large amounts of uncovered or unmapped implementation.

Tasks:

- Use `tracey query status` as the scoreboard after each coverage sweep.
- Use `tracey query uncovered` to find spec rules that still lack implementation references.
- Use `tracey query unmapped` and `tracey query unmapped --path <path>` to find implementation units that still lack Tracey references.
- Backfill Tracey references for the existing CLI, logging, path-resolution, publishing, and fixture-backed test behavior that already exists today.
- When current implementation is real and intentional but not captured by the existing specs, add the missing Tracey rules to the appropriate spec documents.
- When current implementation is accidental, obsolete, or too vague to promise, tighten or remove it instead of forcing a dishonest mapping.
- Keep the implementation-coverage target explicit: the repository is not done until the tracked specs are fully covered on the implementation side.
- After implementation coverage is complete, use `tracey query untested` to identify any remaining verification gaps as a separate follow-up pass.

Definition of done:

- `tracey query status` shows full implementation coverage for the tracked specs.
- `tracey query unmapped` no longer reports unmapped implementation for the tracked code units.
- Existing behavior that remains in the repository is either specified and mapped or intentionally removed.

## Recommended Implementation Order

Build in this order:

1. Phase 0
2. Phase 1
3. Phase 2
4. Phase 3
5. Phase 4
6. Phase 5
7. Phase 6
8. Phase 7
9. Phase 8
10. Phase 9
11. Phase 10
12. Phase 11

This order intentionally validates the architecture before drag-and-drop polish.

## Open Decisions To Resolve During Implementation

- Should output extraction preserve only the file name or the full relative virtual path under the chosen output root?
- Should directory extraction be supported in the first UI version, or should version one stay file-only?
- Should output destinations and tile layout persist across launches immediately, or should persistence wait until the main interactions are stable?
- Should concurrent extraction be limited to one job at first for simpler progress reporting and failure handling?
- Should the UI show backup metadata summary in a dedicated pane, a collapsible inspector, or a top-level modal?

## First Concrete Slice

If work resumes from scratch, start here:

1. Expand the Tracey config so UI requirements are tracked and add the initial UI spec document.
2. Add the `ui` CLI module and register the new command.
3. Add minimal `eframe` startup with the `.bkpi` path displayed in a native window.
4. Add Tracey implementation references for the new command surface and rerun the Tracey queries.
5. Replace the placeholder window with a four-pane `egui_tiles` shell.
6. Implement lazy browsing for `/` and one level of expansion.
7. Add output-root management and a manual enqueue button before attempting drag-and-drop.

That slice gets the project to a visible, testable milestone quickly and de-risks the backend work needed for progress reporting.