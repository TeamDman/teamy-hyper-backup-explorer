# Backup Storage Virtualization Record Of Decisions

Date: 2026-05-06

## Context

This record captures the accepted design decisions for introducing an archive-owned storage virtualization layer between `teamy-hyper-backup-explorer` and the underlying Hyper Backup filesystem.

Primary drivers:

- backup-root access must be fully read-only from application code
- SQLite must never be given a real backup-root path
- repeated read amplification must become visible and reducible through storage-owned metrics
- the new boundary must be adopted across all backup-root content, metadata, and directory enumeration paths

## Accepted Decisions

### 1. Boundary Scope

Question: Should the new boundary be mandatory for every access under the backup root, or only for hot paths?

Accepted answer: Mandatory for all backup-root access.

Why:

- A partial boundary would leave direct reads and direct SQLite opens leaking around the abstraction.
- Safety, caching, and metrics all require one owned access path.

### 2. SQLite Path Access

Question: Should SQLite be completely forbidden from ever receiving a real path inside the backup root?

Accepted answer: Yes. SQLite must never see a real backup path.

Why:

- Passing a real path back into SQLite reintroduces sidecar creation and direct-disk page access.
- The storage boundary must own all SQLite backing reads.

### 3. Ownership Model

Question: Should the read boundary be owned per opened backup archive rather than in a process-global singleton?

Accepted answer: Yes. One boundary per opened backup archive, shared by clones and references.

Why:

- The app already operates on one `BackupArchive` at a time.
- Isolation, cache ownership, metrics attribution, and testing are cleaner with archive-local ownership.
- The implementation should use archive-owned shared state with interior mutability, not a static global.

### 4. Raw Path Capability

Question: Should code outside the storage layer be forbidden from using backup-root `Path` or `PathBuf` values as I/O capabilities?

Accepted answer: Yes. Raw backup-root paths are metadata only; only storage may do I/O.

Why:

- If arbitrary code can still open or stat a backup path, the migration will regress immediately.
- Higher layers should operate on archive-owned handles, logical roles, or storage APIs.

### 5. Read Model From Day One

Question: Should the first implementation support both whole-file caching and range or slice caching?

Accepted answer: Yes. Full implementation and adoption from day one with range support in addition to whole-file support.

Why:

- Existing hot paths already perform true range reads.
- Large files and large SQLite databases make full-file-only virtualization unacceptable.

### 6. Metadata And Directory Enumeration

Question: Should `stat`-style metadata and directory enumeration under the backup root also go through storage?

Accepted answer: Yes. Storage owns stats and directory enumeration too.

Why:

- The boundary must cover all backup-root filesystem authority, not just byte reads.
- Metrics and compliance checks should include metadata and enumeration churn.

### 7. Concurrent Miss Coalescing

Question: When multiple workers request the same file or range concurrently, should storage coalesce the miss into one backing read?

Accepted answer: Yes. Duplicate in-flight reads must coalesce, and waiters should join the in-flight read.

Why:

- Validation already executes with parallel workers.
- Without coalescing, the cache still allows thundering-herd duplicate reads on misses.

### 8. SQLite WAL Handling

Question: If storage observes a non-empty SQLite WAL for a backup-root database, should it hard-fail access?

Accepted answer: Yes. Hard-fail on non-empty WAL.

Why:

- Ignoring a non-empty WAL risks incorrect reads.
- Allowing SQLite to reconcile it from the real path would violate the storage boundary.

### 9. Compliance Enforcement

Question: Should the first implementation include an explicit adoption gate instead of relying on code review discipline?

Accepted answer: Yes. Add an explicit enforcement gate.

Why:

- The migration establishes invariant-level rules, not best-effort guidelines.
- A dedicated compliance script is needed to surface and eventually block unmigrated direct I/O.

### 10. Compliance Tracking Mechanism

Question: How should migration compliance and remaining direct-I/O debt be tracked?

Accepted answer: Create `storage-migration-check.ps1` to grep and programmatically flag unmigrated areas, then use its output to prioritize remaining work.

Why:

- The migration needs a repeatable scoreboard.
- The report should show which files and call sites still bypass storage so implementation order stays evidence-driven.

## Non-Goals For The First Decision Set

- Locking in `DashMap` as the required internal concurrency primitive
- Finalizing cache chunk size, cache byte budget, or SQLite small-database threshold
- Choosing final internal module names beyond the archive-owned storage concept

Those remain implementation details to settle during the migration.