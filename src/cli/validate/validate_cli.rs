use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use crate::hyper::index::ChunkRefResolution;
use crate::hyper::index::detect_continuation_entry_encoding;
use crate::hyper::index::has_shard_at_offset;
use crate::hyper::index::read_continuation_chunk_ref_entry;
use crate::hyper::index::read_file_chunk_record;
use crate::hyper::index::read_virtual_file_record;
use crate::hyper::index::resolve_aux_chunk_ref;
use crate::hyper::index::resolve_chunk_ref;
use crate::ui::is_previewable_image_name;
use crate::ui::validate_previewable_file_bytes;
use arbitrary::Arbitrary;
use eyre::Context;
use eyre::Result;
use facet::Facet;
use figue::{self as args};
use glob::Pattern;
use humansize::DECIMAL;
use humansize::format_size;
use humantime::format_duration;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use tokio::task::JoinSet;
use tracing::debug;
use tracing::error;
use tracing::info;

/// Validate a virtual file or directory by reading files through extraction and decoding known file types.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
#[facet(rename_all = "kebab-case")]
pub struct ValidateArgs {
    /// Path to the `SynologyHyperBackup.bkpi` file.
    #[facet(args::positional)]
    pub bkpi_path: String,

    /// Virtual path or glob to validate.
    #[facet(args::positional)]
    pub virtual_path: String,

    /// Skip the first N matched files.
    #[facet(args::named)]
    pub skip: Option<usize>,

    /// Validate at most N matched files.
    #[facet(args::named)]
    pub limit: Option<usize>,

    /// Stop scheduling new validation work after N failures have been observed.
    #[facet(args::named)]
    pub limit_errors: Option<usize>,

    /// Stop scheduling new validation work after the given wall-clock duration.
    #[facet(args::named)]
    pub stop_after: Option<String>,
}

impl ValidateArgs {
    /// # Errors
    ///
    /// This function will return an error if the backup cannot be opened, if the
    /// virtual path cannot be resolved, or if validation traversal fails.
    pub async fn invoke(self) -> Result<()> {
        let archive = BackupArchive::open(&self.bkpi_path)?;
        let pattern = self.compile_virtual_path_pattern()?;
        let skip = self.skip.unwrap_or(0);
        let limit_errors = self.limit_errors.filter(|limit| *limit > 0);
        let stop_after = self.parse_stop_after()?;
        let parallelism = std::thread::available_parallelism()
            .unwrap_or(NonZeroUsize::MIN)
            .get();
        let started_at = Instant::now();
        let mut collector = ValidationTargetCollector::new(
            &archive,
            &self.virtual_path,
            pattern,
            skip,
            self.limit,
        )?;

        info!(
            bkpi_path = %self.bkpi_path,
            requested_path = %self.virtual_path,
            has_glob = collector.has_glob(),
            skipped_items = skip,
            limited_items = self.limit,
            limit_errors,
            stop_after = self.stop_after.as_deref().unwrap_or("none"),
            parallelism,
            "Starting validation run with iterative target discovery"
        );

        let mut progress = ValidationProgress::new(started_at);
        let mut pending = VecDeque::new();
        let mut in_flight = JoinSet::new();
        let mut failures = Vec::new();
        let mut stopped_due_to_error_limit = false;
        let mut stopped_due_to_time_limit = false;

        while !pending.is_empty() || !in_flight.is_empty() || !collector.is_finished() {
            while in_flight.len() < parallelism {
                if limit_errors.is_some_and(|limit| failures.len() >= limit) {
                    break;
                }
                if stop_after.is_some_and(|limit| progress.elapsed() >= limit) {
                    break;
                }
                if pending.is_empty() {
                    let Some(target) = collector.next_target(&mut progress)? else {
                        progress.discovery_complete = true;
                        break;
                    };
                    progress.total_items += 1;
                    progress.total_bytes = progress
                        .total_bytes
                        .saturating_add(target.compressed_size);
                    progress.total_logical_bytes = progress
                        .total_logical_bytes
                        .saturating_add(target.logical_size);
                    pending.push_back(target);
                }
                let Some(target) = pending.pop_front() else {
                    break;
                };
                progress.started_items += 1;
                log_progress_event("start", &target, &progress, pending.len(), None);
                debug!(
                    item = %target.path.render(),
                    item_size = target.logical_size,
                    item_size_human = %format_size(target.logical_size, DECIMAL),
                    item_compressed_size = target.compressed_size,
                    item_compressed_size_human = %format_size(target.compressed_size, DECIMAL),
                    items_in_queue = pending.len() + in_flight.len(),
                    items_started = progress.started_items,
                    items_completed = progress.completed_items,
                    "Enqueued validation target"
                );
                let archive = archive.clone();
                in_flight.spawn_blocking(move || validate_target(archive, target));
            }

            if !stopped_due_to_time_limit
                && let Some(stop_after) = stop_after
                && progress.elapsed() >= stop_after
            {
                stopped_due_to_time_limit = true;
                let skipped_remaining_items = pending.len();
                let skipped_remaining_bytes = pending
                    .iter()
                    .map(|target| target.compressed_size)
                    .sum::<u64>();
                pending.clear();
                collector.stop();
                info!(
                    stop_after = %format_duration(stop_after),
                    completed_items = progress.completed_items,
                    in_flight_items = in_flight.len(),
                    skipped_remaining_items,
                    skipped_remaining_bytes,
                    skipped_remaining_bytes_human = %format_size(skipped_remaining_bytes, DECIMAL),
                    elapsed = %format_duration(progress.elapsed()),
                    "Wall-clock validation limit reached; no new validation work will be scheduled"
                );
            }

            let Some(joined) = in_flight.join_next().await else {
                if pending.is_empty() && in_flight.is_empty() && collector.is_finished() {
                    progress.discovery_complete = true;
                    break;
                }
                continue;
            };
            let outcome = joined.wrap_err("validation worker panicked or was cancelled")??;
            progress.completed_items += 1;
            progress.completed_bytes = progress
                .completed_bytes
                .saturating_add(outcome.compressed_size);
            if outcome.known_type_decode_checked {
                progress.known_type_decodes += 1;
            }

            let error_message = outcome.error_message.as_deref();
            if let Some(error_message) = error_message {
                error!(
                    item = %outcome.path.render(),
                    error = %error_message,
                    validation_kind = %outcome.validation_kind,
                    item_size = outcome.logical_size,
                    item_size_human = %format_size(outcome.logical_size, DECIMAL),
                    item_compressed_size = outcome.compressed_size,
                    item_compressed_size_human = %format_size(outcome.compressed_size, DECIMAL),
                    items_in_queue = pending.len() + in_flight.len(),
                    items_completed = progress.completed_items,
                    items_total = progress.total_items,
                    items_remaining = progress.items_remaining(),
                    items_per_second = progress.items_per_second(),
                    bytes_processed = progress.completed_bytes,
                    bytes_processed_human = %format_size(progress.completed_bytes, DECIMAL),
                    bytes_total = progress.total_bytes,
                    bytes_total_human = %format_size(progress.total_bytes, DECIMAL),
                    bytes_remaining = progress.bytes_remaining(),
                    bytes_remaining_human = %format_size(progress.bytes_remaining(), DECIMAL),
                    bytes_per_second = progress.bytes_per_second(),
                    bytes_per_second_human = %format_bytes_per_second(progress.bytes_per_second()),
                    eta_items = %format_optional_duration(progress.eta_by_items()),
                    eta_bytes = %format_optional_duration(progress.eta_by_bytes()),
                    elapsed = %format_duration(progress.elapsed()),
                    "Validation failed"
                );
                failures.push(format!("{}: {error_message}", outcome.path.render()));
                if !stopped_due_to_error_limit
                    && let Some(limit_errors) = limit_errors
                    && failures.len() >= limit_errors
                {
                    stopped_due_to_error_limit = true;
                    let skipped_remaining_items = pending.len();
                    let skipped_remaining_bytes = pending
                        .iter()
                        .map(|target| target.compressed_size)
                        .sum::<u64>();
                    pending.clear();
                    collector.stop();
                    info!(
                        limit_errors,
                        failed_items = failures.len(),
                        completed_items = progress.completed_items,
                        in_flight_items = in_flight.len(),
                        skipped_remaining_items,
                        skipped_remaining_bytes,
                        skipped_remaining_bytes_human = %format_size(skipped_remaining_bytes, DECIMAL),
                        "Error limit reached; no new validation work will be scheduled"
                    );
                }
            } else {
                log_progress_event("complete", &outcome.as_target(), &progress, pending.len() + in_flight.len(), Some(&outcome));
            }
        }

        info!(
            requested_path = %self.virtual_path,
            selected_items = progress.total_items,
            completed_items = progress.completed_items,
            failed_items = failures.len(),
            known_type_decodes = progress.known_type_decodes,
            total_bytes = progress.total_bytes,
            total_bytes_human = %format_size(progress.total_bytes, DECIMAL),
            total_logical_bytes = progress.total_logical_bytes,
            total_logical_bytes_human = %format_size(progress.total_logical_bytes, DECIMAL),
            limit_errors,
            stopped_due_to_error_limit,
            stop_after = stop_after.map(|duration| format_duration(duration).to_string()),
            stopped_due_to_time_limit,
            discovery_complete = progress.discovery_complete,
            bytes_per_second_human = %format_bytes_per_second(progress.bytes_per_second()),
            elapsed = %format_duration(progress.elapsed()),
            bytes_per_second = progress.bytes_per_second(),
            items_per_second = progress.items_per_second(),
            "Validation run finished"
        );

        println!(
            "Validated {} file(s) under {} in {}: {} passed, {} failed, {} known-type decode(s) checked",
            progress.completed_items,
            self.virtual_path,
            format_duration(progress.elapsed()),
            progress.completed_items.saturating_sub(failures.len()),
            failures.len(),
            progress.known_type_decodes,
        );

        if stopped_due_to_error_limit
            && let Some(limit_errors) = limit_errors
        {
            println!(
                "Stopped scheduling new work after reaching the error limit of {} failure(s).",
                limit_errors,
            );
        }

        if !failures.is_empty() {
            eyre::bail!(
                "Validation failed for {} of {} completed file(s) under {}",
                failures.len(),
                progress.completed_items,
                self.virtual_path,
            );
        }

        Ok(())
    }

    fn compile_virtual_path_pattern(&self) -> Result<Option<Pattern>> {
        if !contains_glob_meta(&self.virtual_path) {
            return Ok(None);
        }

        Ok(Some(
            Pattern::new(&self.virtual_path)
                .wrap_err_with(|| format!("Invalid virtual path glob {}", self.virtual_path))?,
        ))
    }

    fn parse_stop_after(&self) -> Result<Option<Duration>> {
        self.stop_after
            .as_deref()
            .map(|duration| {
                humantime::parse_duration(duration)
                    .wrap_err_with(|| format!("Invalid --stop-after duration {duration}"))
            })
            .transpose()
    }
}

#[derive(Debug, Clone)]
struct ValidationTarget {
    path: VirtualPath,
    name: String,
    logical_size: u64,
    compressed_size: u64,
}

#[derive(Debug)]
struct ValidationOutcome {
    path: VirtualPath,
    logical_size: u64,
    compressed_size: u64,
    known_type_decode_checked: bool,
    validation_kind: &'static str,
    error_message: Option<String>,
}

impl ValidationOutcome {
    fn as_target(&self) -> ValidationTarget {
        ValidationTarget {
            path: self.path.clone(),
            name: self
                .path
                .file_name()
                .map_or_else(String::new, ToString::to_string),
            logical_size: self.logical_size,
            compressed_size: self.compressed_size,
        }
    }
}

#[derive(Debug)]
struct ValidationProgress {
    total_items: usize,
    total_bytes: u64,
    total_logical_bytes: u64,
    discovered_directories: usize,
    discovered_files: usize,
    started_items: usize,
    completed_items: usize,
    completed_bytes: u64,
    known_type_decodes: usize,
    discovery_complete: bool,
    started_at: Instant,
}

impl ValidationProgress {
    fn new(started_at: Instant) -> Self {
        Self {
            total_items: 0,
            total_bytes: 0,
            total_logical_bytes: 0,
            discovered_directories: 0,
            discovered_files: 0,
            started_items: 0,
            completed_items: 0,
            completed_bytes: 0,
            known_type_decodes: 0,
            discovery_complete: false,
            started_at,
        }
    }

    fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    fn items_remaining(&self) -> usize {
        self.total_items.saturating_sub(self.completed_items)
    }

    fn bytes_remaining(&self) -> u64 {
        self.total_bytes.saturating_sub(self.completed_bytes)
    }

    fn items_per_second(&self) -> f64 {
        let seconds = self.elapsed().as_secs_f64();
        if seconds <= f64::EPSILON {
            return 0.0;
        }
        self.completed_items as f64 / seconds
    }

    fn bytes_per_second(&self) -> f64 {
        let seconds = self.elapsed().as_secs_f64();
        if seconds <= f64::EPSILON {
            return 0.0;
        }
        self.completed_bytes as f64 / seconds
    }

    fn eta_by_items(&self) -> Option<Duration> {
        let rate = self.items_per_second();
        (rate > f64::EPSILON)
            .then(|| Duration::from_secs_f64(self.items_remaining() as f64 / rate))
    }

    fn eta_by_bytes(&self) -> Option<Duration> {
        let rate = self.bytes_per_second();
        (rate > f64::EPSILON)
            .then(|| Duration::from_secs_f64(self.bytes_remaining() as f64 / rate))
    }
}

fn log_progress_event(
    phase: &'static str,
    target: &ValidationTarget,
    progress: &ValidationProgress,
    items_in_queue: usize,
    outcome: Option<&ValidationOutcome>,
) {
    info!(
        phase,
        item = %target.path.render(),
        item_name = %target.name,
        item_size = target.logical_size,
        item_size_human = %format_size(target.logical_size, DECIMAL),
        item_compressed_size = target.compressed_size,
        item_compressed_size_human = %format_size(target.compressed_size, DECIMAL),
        validation_kind = outcome.map_or("extract", |outcome| outcome.validation_kind),
        items_in_queue,
        items_started = progress.started_items,
        items_completed = progress.completed_items,
        items_total = progress.total_items,
        discovered_directories = progress.discovered_directories,
        discovered_files = progress.discovered_files,
        logical_bytes_total = progress.total_logical_bytes,
        logical_bytes_total_human = %format_size(progress.total_logical_bytes, DECIMAL),
        discovery_complete = progress.discovery_complete,
        items_remaining = progress.items_remaining(),
        items_per_second = progress.items_per_second(),
        bytes_processed = progress.completed_bytes,
        bytes_processed_human = %format_size(progress.completed_bytes, DECIMAL),
        bytes_total = progress.total_bytes,
        bytes_total_human = %format_size(progress.total_bytes, DECIMAL),
        bytes_remaining = progress.bytes_remaining(),
        bytes_remaining_human = %format_size(progress.bytes_remaining(), DECIMAL),
        bytes_per_second = progress.bytes_per_second(),
        bytes_per_second_human = %format_bytes_per_second(progress.bytes_per_second()),
        eta_items = %format_optional_duration(progress.eta_by_items()),
        eta_bytes = %format_optional_duration(progress.eta_by_bytes()),
        elapsed = %format_duration(progress.elapsed()),
        "Validation progress"
    );
}

fn log_discovery_event(
    phase: &'static str,
    path: &VirtualPath,
    progress: &ValidationProgress,
    pending_entries: usize,
    extra: Option<DiscoveryEventExtra>,
) {
    let directory_children = extra.and_then(|extra| extra.directory_children);
    let item_compressed_size = extra.and_then(|extra| extra.item_compressed_size);
    let item_compressed_size_human = item_compressed_size.map(|size| format_size(size, DECIMAL));
    let item_logical_size = extra.and_then(|extra| extra.item_logical_size);
    let item_logical_size_human = item_logical_size.map(|size| format_size(size, DECIMAL));

    info!(
        phase,
        item = %path.render(),
        pending_entries,
        discovered_directories = progress.discovered_directories,
        discovered_files = progress.discovered_files,
        matched_items = progress.total_items,
        items_started = progress.started_items,
        items_completed = progress.completed_items,
        logical_bytes_total = progress.total_logical_bytes,
        logical_bytes_total_human = %format_size(progress.total_logical_bytes, DECIMAL),
        compressed_bytes_total = progress.total_bytes,
        compressed_bytes_total_human = %format_size(progress.total_bytes, DECIMAL),
        directory_children,
        item_logical_size,
        item_logical_size_human,
        item_compressed_size,
        item_compressed_size_human,
        elapsed = %format_duration(progress.elapsed()),
        "Validation discovery progress"
    );
}

#[derive(Clone, Copy)]
struct DiscoveryEventExtra {
    directory_children: Option<usize>,
    item_logical_size: Option<u64>,
    item_compressed_size: Option<u64>,
}

fn validate_target(archive: BackupArchive, target: ValidationTarget) -> Result<ValidationOutcome> {
    let bytes = archive.read_virtual_file_bytes(&target.path);
    match bytes {
        Ok(bytes) => {
            let known_type_decode_checked = is_previewable_image_name(&target.name);
            let validation_kind = if known_type_decode_checked {
                "extract+decode"
            } else {
                "extract"
            };
            let error_message = if known_type_decode_checked {
                validate_previewable_file_bytes(&target.name, &bytes)
                    .err()
                    .map(|error| error.to_string())
            } else {
                None
            };
            Ok(ValidationOutcome {
                path: target.path,
                logical_size: target.logical_size,
                compressed_size: target.compressed_size,
                known_type_decode_checked,
                validation_kind,
                error_message,
            })
        }
        Err(error) => Ok(ValidationOutcome {
            path: target.path,
            logical_size: target.logical_size,
            compressed_size: target.compressed_size,
            known_type_decode_checked: false,
            validation_kind: "extract",
            error_message: Some(error.to_string()),
        }),
    }
}

struct ValidationTargetCollector<'a> {
    archive: &'a BackupArchive,
    pattern: Option<Pattern>,
    entries_to_visit: Vec<(VirtualPath, DirectoryEntry)>,
    skip_remaining: usize,
    limit_remaining: Option<usize>,
    stopped: bool,
}

impl<'a> ValidationTargetCollector<'a> {
    fn new(
        archive: &'a BackupArchive,
        virtual_path: &str,
        pattern: Option<Pattern>,
        skip: usize,
        limit: Option<usize>,
    ) -> Result<Self> {
        let root_path = if pattern.is_some() {
            resolve_glob_search_root(archive, virtual_path)?
        } else {
            VirtualPath::default().resolve(virtual_path)?
        };
        let root_entry = if root_path.render() == "/" {
            DirectoryEntry {
                name: "/".to_string(),
                kind: EntryKind::Directory,
                size: 0,
                off_virtual_file: None,
                name_id: None,
            }
        } else {
            archive.resolve_entry(&root_path)?
        };
        Ok(Self {
            archive,
            pattern,
            entries_to_visit: vec![(root_path, root_entry)],
            skip_remaining: skip,
            limit_remaining: limit,
            stopped: false,
        })
    }

    fn has_glob(&self) -> bool {
        self.pattern.is_some()
    }

    fn is_finished(&self) -> bool {
        self.stopped || self.entries_to_visit.is_empty()
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.entries_to_visit.clear();
    }

    fn next_target(&mut self, progress: &mut ValidationProgress) -> Result<Option<ValidationTarget>> {
        if self.stopped {
            return Ok(None);
        }

        if self.limit_remaining == Some(0) {
            self.stop();
            return Ok(None);
        }

        while let Some((path, entry)) = self.entries_to_visit.pop() {
            match entry.kind {
                EntryKind::Directory => {
                    let mut children = self.archive.list_directory(&path)?;
                    progress.discovered_directories += 1;
                    log_discovery_event(
                        "scan-directory",
                        &path,
                        progress,
                        self.entries_to_visit.len(),
                        Some(DiscoveryEventExtra {
                            directory_children: Some(children.len()),
                            item_logical_size: None,
                            item_compressed_size: None,
                        }),
                    );
                    children.reverse();
                    for child in children {
                        let child_path = path.resolve(&child.name)?;
                        self.entries_to_visit.push((child_path, child));
                    }
                }
                EntryKind::File => {
                    progress.discovered_files += 1;
                    if self
                        .pattern
                        .as_ref()
                        .is_some_and(|pattern| !pattern.matches(&path.render()))
                    {
                        continue;
                    }
                    if self.skip_remaining > 0 {
                        self.skip_remaining -= 1;
                        continue;
                    }
                    if let Some(limit_remaining) = &mut self.limit_remaining {
                        if *limit_remaining == 0 {
                            self.stop();
                            return Ok(None);
                        }
                        *limit_remaining -= 1;
                    }

                    let compressed_size = match estimate_virtual_file_compressed_size(self.archive, &entry)
                    {
                        Ok(compressed_size) => compressed_size,
                        Err(error) => {
                            debug!(
                                item_name = %entry.name,
                                item_size = entry.size,
                                error = %error,
                                "Falling back to logical size for compressed-byte estimate"
                            );
                            entry.size
                        }
                    };
                    let target = ValidationTarget {
                        path,
                        name: entry.name,
                        logical_size: entry.size,
                        compressed_size,
                    };
                    log_discovery_event(
                        "discover-target",
                        &target.path,
                        progress,
                        self.entries_to_visit.len(),
                        Some(DiscoveryEventExtra {
                            directory_children: None,
                            item_logical_size: Some(target.logical_size),
                            item_compressed_size: Some(target.compressed_size),
                        }),
                    );
                    return Ok(Some(target));
                }
            }
        }

        Ok(None)
    }
}

fn resolve_glob_search_root(archive: &BackupArchive, virtual_path: &str) -> Result<VirtualPath> {
    let mut exact_prefix = String::new();
    for segment in virtual_path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if contains_glob_meta(segment) {
            break;
        }
        exact_prefix.push('/');
        exact_prefix.push_str(segment);
    }

    if exact_prefix.is_empty() {
        return Ok(VirtualPath::default());
    }

    let prefix_path = VirtualPath::default().resolve(&exact_prefix)?;
    let prefix_entry = archive.resolve_entry(&prefix_path)?;
    if prefix_entry.kind != EntryKind::Directory {
        eyre::bail!(
            "Glob search root {} must resolve to a directory",
            prefix_path.render()
        );
    }
    Ok(prefix_path)
}

fn contains_glob_meta(text: &str) -> bool {
    text.chars().any(|character| matches!(character, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn format_optional_duration(duration: Option<Duration>) -> String {
    duration
        .map(|duration| format_duration(duration).to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_bytes_per_second(bytes_per_second: f64) -> String {
    let rounded = bytes_per_second.max(0.0).round();
    let bounded = if rounded.is_finite() {
        rounded.min(u64::MAX as f64) as u64
    } else {
        u64::MAX
    };
    format!("{}/s", format_size(bounded, DECIMAL))
}

fn estimate_virtual_file_compressed_size(
    archive: &BackupArchive,
    entry: &DirectoryEntry,
) -> Result<u64> {
    let Some(off_virtual_file) = entry.off_virtual_file else {
        eyre::bail!("{} does not have an off_virtual_file pointer", entry.name);
    };
    let virtual_file_record =
        read_virtual_file_record(archive.virtual_file_index_dir_path(), off_virtual_file)?;
    let file_chunk_index_dir =
        archive.file_chunk_index_dir_for_id(virtual_file_record.file_chunk_index_id)?;
    let file_chunk_record =
        read_file_chunk_record(file_chunk_index_dir, u64::from(virtual_file_record.file_chunk_offset))?;
    let chunk_index_dir = archive.chunk_index_dir();
    let bucket_data_dir = archive.bucket_data_dir();
    let mut remaining_logical_bytes = entry.size;
    let mut total_compressed_bytes = 0_u64;

    for &chunk_ref in &file_chunk_record.chunk_index_refs {
        total_compressed_bytes = total_compressed_bytes.saturating_add(sum_resolved_chunk_ref(
            &chunk_index_dir,
            &bucket_data_dir,
            chunk_ref,
            &mut remaining_logical_bytes,
        )?);
        if remaining_logical_bytes == 0 {
            break;
        }
    }

    if remaining_logical_bytes != 0
        && let Some(continuation) = file_chunk_record.continuation
    {
        total_compressed_bytes = total_compressed_bytes.saturating_add(sum_continuation_blocks(
            file_chunk_index_dir,
            &chunk_index_dir,
            &bucket_data_dir,
            &mut remaining_logical_bytes,
            continuation,
        )?);
    }

    Ok(total_compressed_bytes)
}

fn sum_resolved_chunk_ref(
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
    remaining_logical_bytes: &mut u64,
) -> Result<u64> {
    let resolved = resolve_chunk_ref(chunk_index_dir, bucket_data_dir, chunk_ref)?;
    Ok(account_resolved_chunk(ref_to_compressed_size(resolved), remaining_logical_bytes))
}

fn ref_to_compressed_size(resolution: ChunkRefResolution) -> Option<(u64, u64)> {
    match resolution {
        ChunkRefResolution::Data(resolved) => Some((
            u64::from(resolved.index_entry.chunk_size),
            u64::from(resolved.index_entry.original_size),
        )),
        ChunkRefResolution::Skip => None,
    }
}

fn account_resolved_chunk(
    chunk_sizes: Option<(u64, u64)>,
    remaining_logical_bytes: &mut u64,
) -> u64 {
    let Some((compressed_size, logical_size)) = chunk_sizes else {
        return 0;
    };
    *remaining_logical_bytes = remaining_logical_bytes.saturating_sub(logical_size);
    compressed_size
}

fn sum_continuation_blocks(
    file_chunk_index_dir: &Path,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    remaining_logical_bytes: &mut u64,
    continuation: crate::hyper::index::FileChunkContinuation,
) -> Result<u64> {
    let mut total_compressed_bytes = 0_u64;
    let mut current_continuation = Some(continuation);
    while *remaining_logical_bytes != 0 {
        let Some(continuation) = current_continuation.take() else {
            break;
        };

        let continuation_offset = continuation.table_offset + continuation.table_prefix_bytes;
        if has_shard_at_offset(file_chunk_index_dir, continuation_offset) {
            total_compressed_bytes = total_compressed_bytes.saturating_add(
                sum_file_chunk_continuation_block(
                    file_chunk_index_dir,
                    chunk_index_dir,
                    bucket_data_dir,
                    remaining_logical_bytes,
                    continuation_offset,
                    &mut current_continuation,
                )?,
            );
            continue;
        }

        if has_shard_at_offset(chunk_index_dir, continuation_offset) {
            total_compressed_bytes = total_compressed_bytes.saturating_add(
                sum_chunk_index_descriptor_run(
                    chunk_index_dir,
                    bucket_data_dir,
                    remaining_logical_bytes,
                    continuation_offset,
                )?,
            );
            continue;
        }

        eyre::bail!(
            "Continuation target {} does not exist in {} or {}",
            continuation_offset,
            file_chunk_index_dir.display(),
            chunk_index_dir.display(),
        );
    }

    Ok(total_compressed_bytes)
}

fn sum_file_chunk_continuation_block(
    file_chunk_index_dir: &Path,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    remaining_logical_bytes: &mut u64,
    continuation_offset: u64,
    current_continuation: &mut Option<crate::hyper::index::FileChunkContinuation>,
) -> Result<u64> {
    let continuation_encoding =
        detect_continuation_entry_encoding(file_chunk_index_dir, continuation_offset)?;
    let mut total_compressed_bytes = 0_u64;
    let mut entry_offset = continuation_offset;

    loop {
        let entry = read_continuation_chunk_ref_entry(
            file_chunk_index_dir,
            entry_offset,
            continuation_encoding,
        )?;
        let resolved = resolve_aux_chunk_ref(chunk_index_dir, bucket_data_dir, entry.chunk_ref)?;
        total_compressed_bytes = total_compressed_bytes.saturating_add(account_resolved_chunk(
            ref_to_compressed_size(resolved),
            remaining_logical_bytes,
        ));
        if *remaining_logical_bytes == 0 {
            break;
        }

        entry_offset = entry.next_entry_offset;
        if let Some(next_continuation) = entry.next_continuation {
            *current_continuation = Some(next_continuation);
            break;
        }
    }

    Ok(total_compressed_bytes)
}

fn sum_chunk_index_descriptor_run(
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    remaining_logical_bytes: &mut u64,
    mut chunk_ref: u64,
) -> Result<u64> {
    let mut total_compressed_bytes = 0_u64;
    while *remaining_logical_bytes != 0 {
        let resolved = resolve_chunk_ref(chunk_index_dir, bucket_data_dir, chunk_ref)?;
        total_compressed_bytes = total_compressed_bytes.saturating_add(account_resolved_chunk(
            ref_to_compressed_size(resolved),
            remaining_logical_bytes,
        ));
        chunk_ref += 29;
    }

    Ok(total_compressed_bytes)
}
