# Backup Storage Virtualization Implementation Plan

## Goal

Introduce a read-only, archive-owned storage virtualization layer that sits between `teamy-hyper-backup-explorer` and the backup-root filesystem, then migrate all backup-root reads, stats, directory enumeration, and SQLite access to that layer.

The target end state is:

- `BackupArchive` owns one shared storage instance with interior mutability
- application code never performs direct backup-root I/O
- SQLite never receives a real backup-root path
- small files can be served from whole-file cache
- large files can be served from cached ranges or slices
- duplicate in-flight reads coalesce
- storage reports per-file, per-range, and per-call-site migration metrics

## Current Status

- Done so far:
  - Investigated the current hot paths and confirmed direct backup-root I/O still exists in `src/hyper/archive.rs`, `src/hyper/metadata.rs`, `src/hyper/index.rs`, `src/hyper/sqlite.rs`, `src/hyper/extract.rs`, and `src/hyper/vfs.rs`.
  - Confirmed current SQLite access still uses `rusqlite::Connection::open_with_flags(path, ...)` for backup-root databases.
  - Recorded the accepted storage architecture and migration constraints in `docs/notes/storage-virtualization-record-of-decisions.md`.
  - Created `storage-migration-check.ps1` to report unmigrated direct-I/O patterns and prioritize remaining work.
  - Captured the current Tracey baseline with `tracey query status`.
  - Ran `storage-migration-check.ps1` against `src/hyper` and found 34 findings across 6 files, with `src/hyper/sqlite.rs` as the highest-priority migration target and `src/hyper/archive.rs`, `src/hyper/index.rs`, `src/hyper/metadata.rs`, `src/hyper/vfs.rs`, and `src/hyper/extract.rs` following behind it.
- Current focus:
  - Establish the migration artifact set so implementation can proceed without losing architectural decisions.
- Remaining work:
  - Add the storage abstraction, migrate all backup-root call sites, move SQLite behind storage-owned adapters, and wire Tracey coverage to the new behavior surface.
- Next step:
  - Add archive-owned storage scaffolding and migrate the first backup-root stat and directory enumeration paths to it.

## Constraints And Assumptions

- The app operates on a single active `BackupArchive` at a time.
- `BackupArchive` should own the storage boundary and pass it around by reference or clone through shared archive state, not through a process-global singleton.
- Raw backup-root `Path` values are metadata only outside storage.
- Backup-root access must be read-only and must not create or modify sidecars.
- Storage must own content reads, stat-like queries, and directory enumeration.
- Whole-file and range-backed reads must both exist from the first implementation.
- Concurrent identical misses must coalesce.
- Non-empty SQLite WAL files must cause explicit failure.
- The repository uses Tracey and the storage migration should be tracked as first-class behavior work.

## Product Requirements

- Opening a backup archive creates a storage boundary scoped to that archive.
- Storage must expose read-only primitives for:
  - file or entry stat
  - directory enumeration
  - exact range reads
  - whole-file reads
  - SQLite database opening through storage-owned adapters
- Storage must support both small-file whole caching and large-file range or slice caching.
- Storage must expose metrics that identify:
  - hot files by read count
  - bytes served
  - cache hits and misses
  - in-flight miss joins
  - hot ranges or chunks
  - unmigrated direct-I/O debt reported by the migration checker
- Application code must not directly open, stat, or enumerate backup-root paths once migration is complete.

## Architectural Direction

### Archive-Owned Storage

Add a new storage module under `src/hyper` with a public archive-facing boundary. Working shape:

- `BackupArchive` owns `Arc<BackupStorage>`
- `BackupStorage` owns:
  - canonical backup-root identity
  - file and directory metadata cache
  - whole-file cache for small files
  - range or slice cache for large files
  - in-flight read coordination
  - metrics and reporting
  - SQLite integration helpers

### Capability Model

Higher-level code should stop treating backup-root `PathBuf` values as the thing that authorizes I/O.

Preferred access shape:

- storage-owned entry handles or validated archive-relative references
- logical role accessors such as share DB, candidate chunk DB, bucket file, or shard file
- storage methods that return bytes, metadata, directory entries, or SQLite connection wrappers

### SQLite Strategy

- Small SQLite databases: load through storage and open from in-memory bytes.
- Large SQLite databases: open through a storage-owned read-only SQLite VFS.
- Non-empty WAL: hard error.
- SQLite access must not reintroduce direct path-based opens.

### Migration Strategy

- Migrate the boundary outward from `BackupArchive` and `src/hyper`.
- Convert the deepest I/O-owning helpers first.
- Use `storage-migration-check.ps1` as the migration scoreboard.
- Keep the app functional after each phase.

## Tracey Specification Strategy

This change introduces a new behavior area and should get its own dedicated spec instead of being hidden inside the CLI or UI specs.

Planned Tracey work:

- Add `docs/spec/product/storage.md` for storage-boundary requirements.
- Update `.config/tracey/config.styx` to register the storage spec against the relevant `src/hyper/**/*.rs` implementation surface.
- Add implementation references as storage scaffolding and migrated call sites land.
- Use the standard workflow during the migration:
  - `tracey query status`
  - `tracey query uncovered`
  - `tracey query unmapped`
  - `tracey query unmapped --path <path>`
  - `tracey query validate --deny warnings`

Current baseline from `tracey query status` before storage-spec work:

- CLI: 0 of 21 requirements covered
- Publishing: 1 of 8 requirements covered
- Tool standards: 0 of 11 requirements covered
- UI: 15 of 31 requirements covered

That means the repository already carries broad Tracey debt. The storage plan should still add a dedicated spec and use per-path unmapped and uncovered reports to keep the new work visible instead of waiting for repo-wide cleanup.

## Phased Task Breakdown

### Phase 0: Migration Scaffolding And Coverage Setup

Objective: make the storage migration observable before changing behavior.

Tasks:

- Keep `docs/notes/storage-virtualization-record-of-decisions.md` current as design constraints evolve.
- Keep this plan updated after each meaningful implementation session.
- Add `docs/spec/product/storage.md`.
- Register the storage spec in `.config/tracey/config.styx`.
- Run and refine `storage-migration-check.ps1` so it reports prioritized direct-I/O debt.
- Decide when to wire `storage-migration-check.ps1` into `check-all.ps1` in warning-only versus fail-on-findings mode.

Definition of done:

- Storage requirements are tracked in Tracey.
- The migration checker can produce a useful prioritized report.
- The plan and record of decisions are sufficient for a new agent to resume.

### Phase 1: Archive-Owned Storage Skeleton

Objective: make `BackupArchive` own a storage service and start moving filesystem authority into it.

Tasks:

- Add the storage module and archive-owned shared state.
- Canonicalize and store backup-root identity inside storage.
- Introduce storage APIs for file stat, directory stat, directory enumeration, exact range read, and whole-file read.
- Migrate archive validation helpers such as `ensure_file`, `ensure_dir`, and index-directory enumeration to storage.
- Replace obvious `path.exists`, `path.is_file`, and `path.is_dir` checks in `src/hyper` with storage calls where they target the backup root.

Definition of done:

- `BackupArchive` owns storage.
- Core backup-open validation no longer performs direct backup-root I/O outside storage.
- The app still opens archives successfully.

### Phase 2: Core Caching, Coalescing, And Metrics

Objective: make storage functionally useful for both correctness and profiling.

Tasks:

- Implement whole-file caching for small files.
- Implement range or slice caching for large files.
- Implement in-flight miss coalescing for identical reads.
- Add metrics for hits, misses, bytes served, bytes loaded, and joined in-flight misses.
- Add per-file and per-range accounting suitable for validate-run analysis.

Definition of done:

- Storage can serve both whole-file and range reads.
- Duplicate concurrent misses are coalesced.
- Metrics are queryable or dumpable for analysis.

### Phase 3: Raw Reader Migration

Objective: route the deepest byte readers through storage.

Tasks:

- Migrate `src/hyper/index.rs` read helpers away from direct `File::open`, seek, and metadata calls.
- Migrate bucket and shard read helpers in extraction paths to storage.
- Migrate metadata JSON reads in `src/hyper/metadata.rs` to storage whole-file reads.
- Migrate backup-root directory enumeration in `src/hyper/vfs.rs` and related archive helpers.

Definition of done:

- Index, metadata, and virtual-directory traversal no longer perform backup-root direct I/O outside storage.
- Validate and UI directory traversal still work through the new boundary.

### Phase 4: Small SQLite Migration

Objective: eliminate direct path-based SQLite opens for small databases.

Tasks:

- Add storage-owned helpers for opening small SQLite databases from in-memory bytes.
- Migrate share DB access and small DB summaries to the new path.
- Keep or replace the existing share-directory cache so it layers on top of storage rather than bypassing it.
- Verify that no `.db-wal` or `.db-shm` files are created by the small-DB path.

Definition of done:

- Share DB access no longer passes real backup-root paths into SQLite.
- Small DB operations run through storage-owned bytes.

### Phase 5: Large SQLite VFS Migration

Objective: make large SQLite access honor the same storage boundary.

Tasks:

- Implement a read-only SQLite VFS backed by storage range reads.
- Route `candidate_chunk.db` access through that VFS.
- Detect `-wal` and `-shm` sidecars before opening.
- Hard-fail if the WAL exists and is non-empty.

Definition of done:

- Large SQLite access no longer passes backup-root paths into SQLite.
- The large-DB path uses storage-backed page reads and explicit WAL policy.

### Phase 6: Enforcement, Reporting, And Cleanup

Objective: make the migration durable and obvious when it regresses.

Tasks:

- Reduce `storage-migration-check.ps1` findings until the remaining hits are either gone or intentionally allowlisted.
- Decide whether the checker should fail by default in `check-all.ps1`.
- Add storage metrics reporting for validate runs.
- Remove obsolete ad hoc caches or path-based helpers that the storage service has subsumed.
- Add focused tests for storage behavior, SQLite policy, and migration-critical helpers.

Definition of done:

- Direct backup-root I/O outside storage is either eliminated or explicitly justified.
- The migration checker acts as a reliable regression tripwire.
- Storage metrics can identify hot files and read patterns.

## Recommended Implementation Order

1. Phase 0: migration scaffolding, Tracey spec setup, migration checker refinement.
2. Phase 1: archive-owned storage skeleton and backup-open validation migration.
3. Phase 2: caching, coalescing, and metrics.
4. Phase 3: raw reader migration for index, metadata, and directory traversal.
5. Phase 4: small SQLite migration.
6. Phase 5: large SQLite VFS migration.
7. Phase 6: enforcement, reporting, tests, and cleanup.

## Open Decisions

- Exact internal module naming: `storage.rs`, `memfs.rs`, or a split module set.
- Cache byte budget defaults.
- Small-file and small-SQLite thresholds.
- Range chunk sizing strategy.
- Exact internal concurrency primitives, including whether `DashMap` is warranted.
- The shape of storage metrics export and CLI surface.
- When `storage-migration-check.ps1` should become a failing default step in `check-all.ps1`.

## First Concrete Slice

Start with the archive-owned storage skeleton:

- add the storage module under `src/hyper`
- make `BackupArchive` own shared storage state
- move `ensure_file`, `ensure_dir`, and backup-root index-directory enumeration behind storage
- replace the first direct `std::fs::metadata`, `std::fs::read_dir`, and path boolean checks in `src/hyper/archive.rs` and `src/hyper/vfs.rs`
- add the initial storage Tracey spec wiring
- rerun `storage-migration-check.ps1` and `tracey query status` after the slice lands

## Implementation Update 2026-05-07

The storage virtualization migration itself is now functionally complete in the `src/hyper` implementation surface.

Completed work:

- `BackupArchive` now owns shared `BackupStorage` state.
- Backup-root validation, metadata reads, directory enumeration, shard reads, bucket reads, and extraction-time reads have been routed through storage.
- Small SQLite access now opens from storage-owned bytes.
- Large SQLite access now opens through a read-only storage-backed SQLite VFS instead of passing real backup-root paths into SQLite.
- Non-empty SQLite `-wal` files now hard-fail instead of allowing SQLite to create or mutate sidecars.
- `storage-migration-check.ps1` has been refined and currently reports zero direct backup-root I/O findings in `src/hyper`.
- Focused SQLite migration tests pass and the crate builds successfully.

Intentionally unfulfilled requirement:

- The plan originally called for large files to be served from cached ranges or slices. The current implementation does not yet implement partial chunk or range caching beyond direct range reads backed by whole-file caching for smaller files. This requirement remains intentionally unfulfilled and should stay visible until a real partial-fetching strategy exists.

What this implementation does not claim to have finished:

- It does not yet provide full storage metrics for validate or profiling runs.
- It does not yet coalesce duplicate in-flight misses.
- It does not yet include dedicated Tracey spec wiring for the storage surface.
- It does not yet guarantee Tracy span coverage at every storage layer boundary.

Profiling and tracing follow-up required:

- The storage layer should gain Tracy spans at every level of the read path so profiling can isolate archive open, metadata fetches, whole-file reads, direct range reads, SQLite open decisions, SQLite VFS reads, and cache-hit or cache-miss behavior.
- Existing Tracy coverage is currently uneven: some SQLite query paths are instrumented, but the storage layer itself is not yet comprehensively spanned.

Metrics direction for the next phase:

- The most important storage metric is cache hits, not just misses.
- In this middleware design, a cache hit is a signal that higher-level code asked storage for bytes it should likely still have been holding.
- Repeated cache hits for the same file therefore indicate potentially uncomfortable read-pattern regressions, such as re-reading the same file shortly after a previous read instead of retaining the bytes in the caller.
- When the `tracy` feature is enabled, storage should be extended to record caller identity for cache hits and maintain a deduplicated per-file caller summary.
- Once a file crosses an `n`th-hit threshold, the implementation should emit a deduplicated caller report ordered by descending call count so validate and profiling runs can identify the hottest accidental reread sites quickly.

Recommended next work after the migration:

- Add dedicated `docs/spec/product/storage.md` coverage and register it in `.config/tracey/config.styx`.
- Add end-to-end Tracy spans to `src/hyper/storage.rs` and the storage-backed SQLite VFS path.
- Add storage hit-focused metrics and caller aggregation behind the `tracy` feature.
- Decide whether `storage-migration-check.ps1` should be wired into `check-all.ps1` as warning-only or failing enforcement.