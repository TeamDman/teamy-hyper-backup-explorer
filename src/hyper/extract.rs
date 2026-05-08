use crate::hyper::archive::BackupArchive;
use crate::hyper::index::ChunkRefResolution;
use crate::hyper::index::FileChunkContinuation;
use crate::hyper::index::ResolvedChunkRef;
use crate::hyper::index::detect_continuation_entry_encoding;
use crate::hyper::index::has_shard_at_offset;
use crate::hyper::index::read_bucket_chunk_bytes;
use crate::hyper::index::read_continuation_chunk_ref_entry;
use crate::hyper::index::read_file_chunk_record;
use crate::hyper::index::read_virtual_file_record;
use crate::hyper::index::resolve_aux_chunk_ref;
use crate::hyper::index::resolve_chunk_ref_cancellable;
use crate::hyper::sqlite::CandidateChunkManifest;
use crate::hyper::sqlite::CandidateChunkManifestSource;
use crate::hyper::sqlite::CandidateChunkRecord;
use crate::hyper::sqlite::load_candidate_chunk_manifest;
use crate::hyper::storage::BackupStorage;
use crate::hyper::vfs::EntryKind;
use crate::hyper::vfs::VirtualPath;
use eyre::Context;
use eyre::ContextCompat;
use eyre::Result;
use eyre::bail;
use lz4_flex::block::decompress;
use lz4_flex::block::decompress_size_prepended;
use lz4_flex::block::decompress_with_dict;
use md5::Digest;
use md5::Md5;
use std::fmt::Write as FmtWrite;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;
use tracing::debug;
#[cfg(feature = "tracy")]
use tracing::debug_span;

const MAX_LZ4_DICT_BYTES: usize = 64 * 1024;

/// # Errors
///
/// This function will return an error if the source entry cannot be resolved,
/// if the file format requires unsupported transforms, or if writing fails.
pub fn copy_virtual_file(
    archive: &BackupArchive,
    source: &VirtualPath,
    destination: &Path,
) -> Result<PathBuf> {
    let entry = archive.resolve_entry(source)?;
    if entry.kind != EntryKind::File {
        bail!("{} is not a file", source.render());
    }

    let final_destination = resolve_destination_path(archive, source, destination)?;
    if let Some(parent) = final_destination.parent() {
        std::fs::create_dir_all(parent).wrap_err_with(|| {
            format!(
                "Failed to create destination directory {}",
                parent.display()
            )
        })?;
    }

    let mut output = std::fs::File::create(&final_destination).wrap_err_with(|| {
        format!(
            "Failed to create destination file {}",
            final_destination.display()
        )
    })?;

    write_virtual_file_to_writer(
        archive,
        source,
        &entry,
        &mut output,
        &final_destination.display().to_string(),
        || false,
    )?;

    Ok(final_destination)
}

/// # Errors
///
/// This function will return an error if the source entry cannot be resolved,
/// if the file format requires unsupported transforms, or if reading fails.
pub fn read_virtual_file_bytes(archive: &BackupArchive, source: &VirtualPath) -> Result<Vec<u8>> {
    read_virtual_file_bytes_cancellable(archive, source, || false)
}

/// # Errors
///
/// This function will return an error if the source entry cannot be resolved,
/// if the file format requires unsupported transforms, if reading fails, or if
/// the operation is cancelled.
pub fn read_virtual_file_bytes_cancellable(
    archive: &BackupArchive,
    source: &VirtualPath,
    should_cancel: impl FnMut() -> bool,
) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("read_virtual_file_bytes_cancellable").entered();

    let entry = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("resolve_virtual_read_entry").entered();
        archive.resolve_entry(source)?
    };
    read_virtual_file_bytes_from_entry_cancellable(archive, source, &entry, should_cancel)
}

/// # Errors
///
/// This function will return an error if the provided source entry is not a
/// file, if the file format requires unsupported transforms, if reading fails,
/// or if the operation is cancelled.
pub fn read_virtual_file_bytes_from_entry_cancellable(
    archive: &BackupArchive,
    source: &VirtualPath,
    entry: &crate::hyper::DirectoryEntry,
    should_cancel: impl FnMut() -> bool,
) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("read_virtual_file_bytes_from_entry_cancellable").entered();

    if entry.kind != EntryKind::File {
        bail!("{} is not a file", source.render());
    }

    let capacity = usize::try_from(entry.size)
        .wrap_err_with(|| format!("{} is too large to buffer in memory", source.render()))?;
    let mut output = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("allocate_virtual_read_buffer").entered();
        Vec::with_capacity(capacity)
    };
    let () = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("copy_virtual_file_to_memory_buffer").entered();
        write_virtual_file_to_writer(
            archive,
            source,
            entry,
            &mut output,
            "memory buffer",
            should_cancel,
        )?;
    };
    Ok(output)
}

#[expect(
    clippy::too_many_lines,
    reason = "virtual-file extraction keeps the full copy pipeline in one place for now"
)]
fn write_virtual_file_to_writer<W: Write>(
    archive: &BackupArchive,
    source: &VirtualPath,
    entry: &crate::hyper::DirectoryEntry,
    output: &mut W,
    target_label: &str,
    mut should_cancel: impl FnMut() -> bool,
) -> Result<u64> {
    let copy_started_at = Instant::now();
    if entry.size == 0 {
        return Ok(0);
    }

    if should_cancel() {
        bail!("operation cancelled while reading {}", source.render());
    }

    #[cfg(feature = "tracy")]
    let _span = debug_span!("write_virtual_file_to_writer").entered();

    let (file_chunk_index_dir, file_chunk_record, candidate_manifest) = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("prepare_virtual_file_copy").entered();

        let Some(off_virtual_file) = entry.off_virtual_file else {
            bail!(
                "{} does not have an off_virtual_file pointer",
                source.render()
            );
        };

        debug!(
            source = %source.render(),
            size = entry.size,
            off_virtual_file,
            target_label,
            "Preparing virtual file copy"
        );

        let virtual_record = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("read_virtual_file_record").entered();
            read_virtual_file_record(
                archive.storage(),
                archive.virtual_file_index_dir_path(),
                off_virtual_file,
            )?
        };
        let file_chunk_index_dir =
            archive.file_chunk_index_dir_for_id(virtual_record.file_chunk_index_id)?;
        let file_chunk_record = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("read_file_chunk_record").entered();
            read_file_chunk_record(
                archive.storage(),
                file_chunk_index_dir,
                u64::from(virtual_record.file_chunk_offset),
            )?
        };
        debug!(
            source = %source.render(),
            file_chunk_index_id = virtual_record.file_chunk_index_id,
            file_chunk_offset = virtual_record.file_chunk_offset,
            primary_chunk_refs = file_chunk_record.chunk_index_refs.len(),
            has_continuation = file_chunk_record.continuation.is_some(),
            elapsed = %humantime::format_duration(copy_started_at.elapsed()),
            "Loaded virtual file chunk record"
        );
        let candidate_manifest = if let Some(name_id) = entry.name_id.as_deref() {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("load_candidate_chunk_manifest").entered();
            let manifest = load_candidate_chunk_manifest(
                archive.storage(),
                &archive.candidate_chunk_db_path(),
                name_id,
            )?;
            debug!(
                source = %source.render(),
                name_id,
                candidate_records = manifest.as_ref().map_or(0, |manifest| manifest.records.len()),
                first_candidate_logical_size = manifest.as_ref().and_then(|manifest| manifest.records.first()).map(|record| record.logical_size),
                first_candidate_md5 = manifest.as_ref().and_then(|manifest| manifest.records.first()).map(format_candidate_md5),
                first_candidate_flags = manifest.as_ref().and_then(|manifest| manifest.records.first()).map(|record| record.flags),
                first_candidate_next_logical_size = manifest.as_ref().and_then(|manifest| manifest.records.first()).map(|record| record.next_logical_size),
                first_candidate_crc32 = manifest.as_ref().and_then(|manifest| manifest.records.first()).map(|record| format!("0x{:08x}", record.crc32)),
                elapsed = %humantime::format_duration(copy_started_at.elapsed()),
                "Loaded candidate chunk manifest"
            );
            manifest
        } else {
            debug!(
                source = %source.render(),
                elapsed = %humantime::format_duration(copy_started_at.elapsed()),
                "No candidate chunk manifest name id for virtual file"
            );
            None
        };

        (file_chunk_index_dir, file_chunk_record, candidate_manifest)
    };
    let chunk_index_dir = archive.chunk_index_dir();
    let bucket_data_dir = archive.bucket_data_dir();
    let mut remaining = entry.size;
    let mut copy_state = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("initialize_virtual_file_copy_state").entered();
        CopyState {
            storage: archive.storage(),
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source,
            initial_size: entry.size,
            target_label,
            candidate_manifest,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),
            lz4_dict: Vec::new(),
            output,
            should_cancel: Box::new(should_cancel),
        }
    };

    remaining = copy_primary_chunk_refs(
        &mut copy_state,
        remaining,
        &file_chunk_record.chunk_index_refs,
    )?;

    if remaining != 0
        && let Some(continuation) = file_chunk_record.continuation
    {
        copy_state.check_cancelled()?;

        remaining = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("copy_continuation_blocks").entered();
            copy_continuation_blocks(
                file_chunk_index_dir,
                &mut copy_state,
                remaining,
                continuation,
            )?
        };
    }

    if remaining != 0 {
        bail!(
            "Copy for {} ended with {} bytes remaining",
            source.render(),
            remaining,
        );
    }

    Ok(entry.size)
}

fn copy_primary_chunk_refs<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    chunk_index_refs: &[u64],
) -> Result<u64> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("copy_primary_chunk_refs").entered();

    let mut remaining = remaining;
    for (chunk_ref_index, &chunk_ref) in chunk_index_refs.iter().enumerate() {
        copy_state.check_cancelled()?;
        let remaining_before = remaining;
        debug!(
            source = %copy_state.source.render(),
            chunk_ref_index,
            chunk_ref,
            remaining_before,
            "Resolving primary chunk ref"
        );

        let candidate_window = copy_state.peek_candidate_window(chunk_ref);
        let resolved = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("resolve_chunk_ref").entered();
            match resolve_chunk_ref_cancellable(
                copy_state.storage,
                copy_state.chunk_index_dir,
                copy_state.bucket_data_dir,
                chunk_ref,
                || (copy_state.should_cancel)(),
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    if let Some(candidate_window) = candidate_window.as_ref() {
                        return Err(error).wrap_err_with(|| {
                            format!(
                                "Unsupported primary chunk descriptor while copying {}: chunk_ref={} candidate_record_index={} candidate_chunk_ref={} candidate_logical_size={}. The vendor reader resolves bucket records from descriptor-provided file-index offsets; pool-wide candidate scans are intentionally disabled.",
                                copy_state.source.render(),
                                chunk_ref,
                                candidate_window.record_index,
                                candidate_window.current.chunk_ref,
                                candidate_window.current.logical_size,
                            )
                        });
                    }
                    return Err(error).wrap_err_with(|| {
                        format!(
                            "Unsupported primary chunk descriptor while copying {}: chunk_ref={}",
                            copy_state.source.render(),
                            chunk_ref,
                        )
                    });
                }
            }
        };
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(copy_state, remaining, chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
        debug!(
            source = %copy_state.source.render(),
            chunk_ref_index,
            chunk_ref,
            remaining_before,
            remaining_after = remaining,
            "Copied primary chunk ref"
        );
        if remaining == remaining_before {
            bail!(
                "Copy for {} made no progress at primary chunk ref {} with {} bytes remaining",
                copy_state.source.render(),
                chunk_ref,
                remaining,
            );
        }
        if remaining == 0 {
            break;
        }
    }

    Ok(remaining)
}

struct CopyState<'a, W: Write> {
    storage: &'a BackupStorage,
    chunk_index_dir: &'a Path,
    bucket_data_dir: &'a Path,
    source: &'a VirtualPath,
    initial_size: u64,
    target_label: &'a str,
    candidate_manifest: Option<CandidateChunkManifest>,
    next_candidate_record_index: usize,
    next_candidate_logical_offset: u64,
    alternate_stream_plan: Option<AlternateLogicalStreamPlan>,
    alternate_stream_index: AlternateStreamIndexCache,
    lz4_dict: Vec<u8>,
    output: &'a mut W,
    should_cancel: Box<dyn FnMut() -> bool + 'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateChunkWindow {
    record_index: usize,
    current: CandidateChunkRecord,
    next: Option<CandidateChunkRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VendorPreparedChunkHint {
    logical_size: u32,
    prepared_size: u32,
    crc32: u32,
    aux_md5_seed: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AlternateLogicalStreamPlan {
    bucket_segment_id: u32,
    bucket_id: u32,
    stream_base_offset: u64,
}

#[derive(Debug, Default)]
struct AlternateStreamIndexCache {
    logged_scan_miss: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BucketIndexRecord {
    logical_size: u32,
    bucket_offset: u32,
    original_size: u32,
    md5: [u8; 16],
}

impl CandidateChunkWindow {
    fn vendor_prepared_chunk_hint(&self) -> Option<VendorPreparedChunkHint> {
        let next = self.next.as_ref()?;
        (self.current.next_logical_size == next.logical_size).then_some(VendorPreparedChunkHint {
            logical_size: self.current.logical_size,
            prepared_size: self.current.next_logical_size,
            crc32: self.current.crc32,
            aux_md5_seed: next.md5,
        })
    }
}

impl<W: Write> CopyState<'_, W> {
    fn check_cancelled(&mut self) -> Result<()> {
        if (self.should_cancel)() {
            bail!("operation cancelled while reading {}", self.source.render());
        }
        Ok(())
    }

    fn peek_candidate_window(&self, chunk_ref: u64) -> Option<CandidateChunkWindow> {
        let manifest = self.candidate_manifest.as_ref()?;
        let records = &manifest.records;
        let record_index = self.next_candidate_record_index;
        let current = records.get(record_index)?.clone();
        let next = records.get(record_index + 1).cloned();

        let matches_current_chunk = match manifest.source {
            CandidateChunkManifestSource::Direct
            | CandidateChunkManifestSource::CandFileSidecar => current.chunk_ref == chunk_ref,
            CandidateChunkManifestSource::FileIndirection => true,
        };
        if !matches_current_chunk {
            return None;
        }

        Some(CandidateChunkWindow {
            record_index,
            current,
            next,
        })
    }

    fn next_candidate_window(&mut self, chunk_ref: u64) -> Option<CandidateChunkWindow> {
        let window = self.peek_candidate_window(chunk_ref)?;

        self.next_candidate_record_index += 1;
        self.next_candidate_logical_offset += u64::from(window.current.logical_size);
        Some(window)
    }

    fn candidate_logical_prefix_len(&self, candidate_window: &CandidateChunkWindow) -> u64 {
        if candidate_window.record_index + 1 == self.next_candidate_record_index {
            return self
                .next_candidate_logical_offset
                .saturating_sub(u64::from(candidate_window.current.logical_size));
        }

        self.candidate_manifest.as_ref().map_or(0, |manifest| {
            manifest
                .records
                .iter()
                .take(candidate_window.record_index)
                .map(|record| u64::from(record.logical_size))
                .sum()
        })
    }
}

fn format_candidate_md5(record: &CandidateChunkRecord) -> String {
    let mut md5_hex = String::with_capacity(record.md5.len() * 2);
    for byte in &record.md5 {
        let _ = write!(md5_hex, "{byte:02x}");
    }
    md5_hex
}

fn write_resolved_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    chunk_ref: u64,
    resolved: &ResolvedChunkRef,
) -> Result<u64> {
    copy_state.check_cancelled()?;

    #[cfg(feature = "tracy")]
    let _span = debug_span!("write_resolved_chunk").entered();

    let candidate_window = copy_state.next_candidate_window(chunk_ref);
    let candidate_chunk = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("resolve_candidate_chunk_source").entered();
        resolve_file_indirected_candidate_chunk(copy_state, candidate_window.as_ref())?
    };
    copy_state.check_cancelled()?;
    let raw_chunk_bytes = match candidate_chunk.as_ref() {
        Some(candidate_chunk) => candidate_chunk.raw_chunk_bytes.clone(),
        None => read_verified_chunk_bytes(copy_state, resolved)?,
    };
    copy_state.check_cancelled()?;
    let transform_resolved = candidate_chunk
        .as_ref()
        .map_or(resolved, |candidate_chunk| &candidate_chunk.resolved);
    let chunk_bytes = transform_chunk_bytes(
        copy_state,
        remaining,
        transform_resolved,
        &raw_chunk_bytes,
        candidate_window.as_ref(),
    )?;
    copy_state.check_cancelled()?;

    let write_len = usize::try_from(remaining.min(u64::try_from(chunk_bytes.len())?))?;
    let () = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("write_chunk_bytes").entered();
        copy_state
            .output
            .write_all(&chunk_bytes[..write_len])
            .wrap_err_with(|| format!("Failed to write {}", copy_state.target_label))?;
        copy_state.push_lz4_dict_bytes(&chunk_bytes[..write_len]);
    };
    Ok(remaining - u64::try_from(write_len)?)
}

#[derive(Debug, Clone)]
struct CandidateResolvedChunk {
    resolved: ResolvedChunkRef,
    raw_chunk_bytes: Vec<u8>,
}

fn read_verified_chunk_bytes<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    resolved: &ResolvedChunkRef,
) -> Result<Vec<u8>> {
    copy_state.check_cancelled()?;

    #[cfg(feature = "tracy")]
    let _span = debug_span!("read_verified_chunk_bytes").entered();

    let raw_chunk_bytes = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("read_bucket_chunk_bytes").entered();
        read_bucket_chunk_bytes(
            copy_state.storage,
            copy_state.bucket_data_dir,
            resolved.bucket_segment_id,
            resolved.bucket_id,
            resolved.index_entry.bucket_offset,
            resolved.index_entry.chunk_size,
        )?
    };
    copy_state.check_cancelled()?;
    if !(matches!(resolved.flags, 0x28 | 0x2A) && resolved.index_entry.checksum == [0; 16]) {
        let checksum = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("verify_chunk_checksum").entered();
            Md5::digest(&raw_chunk_bytes)
        };
        copy_state.check_cancelled()?;
        if checksum.as_slice() != resolved.index_entry.checksum {
            bail!(
                "Chunk checksum mismatch while copying {} from bucket {}/{}",
                copy_state.source.render(),
                resolved.bucket_segment_id,
                resolved.bucket_id,
            );
        }
    }
    Ok(raw_chunk_bytes)
}

fn resolve_file_indirected_candidate_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    candidate_window: Option<&CandidateChunkWindow>,
) -> Result<Option<CandidateResolvedChunk>> {
    let Some(candidate_window) = candidate_window else {
        return Ok(None);
    };
    let Some(manifest) = copy_state.candidate_manifest.as_ref() else {
        return Ok(None);
    };
    if manifest.source != CandidateChunkManifestSource::FileIndirection {
        return Ok(None);
    }

    let resolved = match resolve_chunk_ref_cancellable(
        copy_state.storage,
        copy_state.chunk_index_dir,
        copy_state.bucket_data_dir,
        candidate_window.current.chunk_ref,
        || (copy_state.should_cancel)(),
    )? {
        ChunkRefResolution::Data(resolved) => resolved,
        ChunkRefResolution::Skip => {
            bail!(
                "FILE-indirected candidate chunk_ref 0x{:X} unexpectedly resolved to Skip for {}",
                candidate_window.current.chunk_ref,
                copy_state.source.render(),
            )
        }
    };
    let raw_chunk_bytes = read_verified_chunk_bytes(copy_state, &resolved)?;
    Ok(Some(CandidateResolvedChunk {
        resolved,
        raw_chunk_bytes,
    }))
}

impl<W: Write> CopyState<'_, W> {
    fn push_lz4_dict_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        self.lz4_dict.extend_from_slice(bytes);
        if self.lz4_dict.len() > MAX_LZ4_DICT_BYTES {
            let keep_from = self.lz4_dict.len() - MAX_LZ4_DICT_BYTES;
            self.lz4_dict.drain(..keep_from);
        }
    }
}

fn transform_chunk_bytes<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    resolved: &ResolvedChunkRef,
    raw_chunk_bytes: &[u8],
    candidate_window: Option<&CandidateChunkWindow>,
) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("transform_chunk_bytes").entered();

    let raw_matches_candidate = raw_chunk_matches_candidate(resolved, candidate_window);

    if let Some(bytes) = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("try_resolve_alternate_logical_stream_chunk").entered();
        try_resolve_alternate_logical_stream_chunk(copy_state, resolved, candidate_window)?
    } {
        return Ok(bytes);
    }

    if !chunk_requires_transform(resolved) {
        if !raw_matches_candidate {
            let candidate_context = format_candidate_transform_context(candidate_window);
            let transformed = try_lz4_transform(
                raw_chunk_bytes,
                resolved.index_entry.original_size,
                candidate_window,
                &copy_state.lz4_dict,
            )
            .wrap_err_with(|| {
                format!(
                    "Raw chunk bytes in {} do not match the candidate manifest checksum and no supported transform matched: chunk_size={} original_size={} {}{}",
                    copy_state.source.render(),
                    resolved.index_entry.chunk_size,
                    resolved.index_entry.original_size,
                    format_chunk_transform_context(resolved),
                    candidate_context,
                )
            })?;
            if remaining == copy_state.initial_size
                && is_known_image_path(copy_state.source)
                && !looks_like_image_header(copy_state.source, &transformed)
            {
                bail!(
                    "Unsupported transformed chunk in {}: chunk_size={} original_size={} {}; recovered bytes did not yield a recognizable image header",
                    copy_state.source.render(),
                    resolved.index_entry.chunk_size,
                    resolved.index_entry.original_size,
                    format_chunk_transform_context(resolved),
                );
            }
            return Ok(transformed);
        }
        return Ok(raw_chunk_bytes.to_vec());
    }

    let transform_context = format_chunk_transform_context(resolved);
    let candidate_context = format_candidate_transform_context(candidate_window);
    let vendor_prepared_hint = vendor_prepared_chunk_hint_for_resolved(resolved, candidate_window);

    let transformed = try_lz4_transform(
        raw_chunk_bytes,
        resolved.index_entry.original_size,
        candidate_window,
        &copy_state.lz4_dict,
    )
    .wrap_err_with(|| {
        let unsupported_reason = if vendor_prepared_hint.is_some() {
            "vendor-prepared chunk path detected but unsupported"
        } else {
            "decrypt/decompress support for flagged chunks is not implemented yet"
        };
        format!(
            "Unsupported transformed chunk in {}: chunk_size={} original_size={} {}{}; {}",
            copy_state.source.render(),
            resolved.index_entry.chunk_size,
            resolved.index_entry.original_size,
            transform_context,
            candidate_context,
            unsupported_reason,
        )
    })?;

    if candidate_window.is_none()
        && resolved.flags == 0x6A
        && !looks_like_any_image_header(&transformed)
    {
        bail!(
            "Unsupported transformed chunk in {}: chunk_size={} original_size={} {}; missing candidate metadata for non-image transformed chunk",
            copy_state.source.render(),
            resolved.index_entry.chunk_size,
            resolved.index_entry.original_size,
            transform_context,
        );
    }

    if remaining == copy_state.initial_size
        && is_known_image_path(copy_state.source)
        && !looks_like_image_header(copy_state.source, &transformed)
    {
        bail!(
            "Unsupported transformed chunk in {}: chunk_size={} original_size={} {}; LZ4 transform did not yield a recognizable image header",
            copy_state.source.render(),
            resolved.index_entry.chunk_size,
            resolved.index_entry.original_size,
            transform_context,
        );
    }

    Ok(transformed)
}

fn try_resolve_alternate_logical_stream_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    resolved: &ResolvedChunkRef,
    candidate_window: Option<&CandidateChunkWindow>,
) -> Result<Option<Vec<u8>>> {
    let candidate_window = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("alternate_logical_stream_quick_checks").entered();

        let Some(candidate_window) = candidate_window else {
            return Ok(None);
        };
        if copy_state
            .candidate_manifest
            .as_ref()
            .is_some_and(|manifest| {
                manifest.source == CandidateChunkManifestSource::FileIndirection
            })
        {
            return Ok(None);
        }
        if !chunk_might_use_alternate_logical_stream(resolved, Some(candidate_window)) {
            return Ok(None);
        }
        candidate_window
    };

    let manifest = copy_state
        .candidate_manifest
        .as_ref()
        .expect("candidate window implies a candidate manifest");
    let manifest = manifest.clone();
    let logical_offset = copy_state.candidate_logical_prefix_len(candidate_window);
    if let Some(bytes) = read_vendor_prepared_logical_stream_chunk(
        copy_state.storage,
        copy_state.bucket_data_dir,
        resolved,
        logical_offset,
        candidate_window,
    )? {
        return Ok(Some(bytes));
    }

    if let Some(plan) = copy_state.alternate_stream_plan.clone() {
        copy_state.check_cancelled()?;
        let bytes = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("alternate_logical_stream_read_cached_plan").entered();
            read_alternate_stream_chunk_bytes(
                copy_state.storage,
                copy_state.bucket_data_dir,
                &manifest,
                logical_offset,
                candidate_window,
                &plan,
            )?
        };
        copy_state.check_cancelled()?;
        if let Some(bytes) = bytes {
            return Ok(Some(bytes));
        }
        copy_state.alternate_stream_plan = None;
    }

    if let Some(plan) = find_alternate_stream_plan(
        copy_state.storage,
        copy_state.bucket_data_dir,
        logical_offset,
        candidate_window,
    )? {
        copy_state.alternate_stream_plan = Some(plan.clone());
        copy_state.check_cancelled()?;
        let bytes = read_alternate_stream_chunk_bytes(
            copy_state.storage,
            copy_state.bucket_data_dir,
            &manifest,
            logical_offset,
            candidate_window,
            &plan,
        )?;
        copy_state.check_cancelled()?;
        if let Some(bytes) = bytes {
            return Ok(Some(bytes));
        }
        copy_state.alternate_stream_plan = None;
    }

    if !copy_state.alternate_stream_index.logged_scan_miss {
        copy_state.alternate_stream_index.logged_scan_miss = true;
        debug!(
            source = %copy_state.source.render(),
            candidate_record_index = candidate_window.record_index,
            candidate_chunk_ref = candidate_window.current.chunk_ref,
            candidate_logical_size = candidate_window.current.logical_size,
            logical_offset,
            "Alternate logical stream pool-index scan did not find a matching stream"
        );
    }

    Ok(None)
}

fn find_alternate_stream_plan(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    logical_offset: u64,
    candidate_window: &CandidateChunkWindow,
) -> Result<Option<AlternateLogicalStreamPlan>> {
    for segment_entry in storage.read_dir(bucket_data_dir)? {
        if !segment_entry.metadata().is_dir() {
            continue;
        }

        let Ok(bucket_segment_id) = segment_entry.file_name().parse::<u32>() else {
            continue;
        };

        for index_entry in storage.read_dir(segment_entry.path())? {
            if !index_entry.metadata().is_file()
                || !Path::new(index_entry.file_name())
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("index"))
            {
                continue;
            }

            let Some(bucket_id_text) = index_entry.file_name().strip_suffix(".index") else {
                continue;
            };
            let Ok(bucket_id) = bucket_id_text.parse::<u32>() else {
                continue;
            };

            let index_bytes = storage.read_all(index_entry.path())?;
            if let Some(stream_base_offset) = find_stream_base_offset_in_bucket_index(
                &index_bytes,
                logical_offset,
                candidate_window,
            )? {
                return Ok(Some(AlternateLogicalStreamPlan {
                    bucket_segment_id,
                    bucket_id,
                    stream_base_offset,
                }));
            }
        }
    }

    Ok(None)
}

fn find_stream_base_offset_in_bucket_index(
    index_bytes: &[u8],
    logical_offset: u64,
    candidate_window: &CandidateChunkWindow,
) -> Result<Option<u64>> {
    let records = parse_bucket_index_records(index_bytes)?;
    for (index, record) in records.iter().enumerate() {
        if !bucket_index_record_matches_candidate(record, &candidate_window.current) {
            continue;
        }

        let Some(stream_base_offset) = u64::from(record.bucket_offset).checked_sub(logical_offset)
        else {
            continue;
        };

        if let Some(next_candidate) = &candidate_window.next {
            let Some(next_record) = records.get(index + 1) else {
                continue;
            };
            if !bucket_index_record_matches_candidate(next_record, next_candidate) {
                continue;
            }

            let expected_next_offset = u64::from(record.bucket_offset)
                .checked_add(u64::from(candidate_window.current.logical_size))
                .wrap_err("alternate logical stream next offset overflowed")?;
            if u64::from(next_record.bucket_offset) != expected_next_offset {
                continue;
            }
        }

        return Ok(Some(stream_base_offset));
    }

    Ok(None)
}

fn parse_bucket_index_records(index_bytes: &[u8]) -> Result<Vec<BucketIndexRecord>> {
    const BUCKET_INDEX_RECORD_LEN: usize = 32;

    if !index_bytes.len().is_multiple_of(BUCKET_INDEX_RECORD_LEN) {
        bail!(
            "Bucket index bytes length {} is not a multiple of {}",
            index_bytes.len(),
            BUCKET_INDEX_RECORD_LEN,
        );
    }

    let mut records = Vec::with_capacity(index_bytes.len() / BUCKET_INDEX_RECORD_LEN);
    for chunk in index_bytes.chunks_exact(BUCKET_INDEX_RECORD_LEN) {
        let mut md5 = [0_u8; 16];
        md5.copy_from_slice(&chunk[12..28]);
        records.push(BucketIndexRecord {
            logical_size: u32::from_be_bytes(chunk[0..4].try_into().expect("slice should fit")),
            bucket_offset: u32::from_be_bytes(chunk[4..8].try_into().expect("slice should fit")),
            original_size: u32::from_be_bytes(chunk[8..12].try_into().expect("slice should fit")),
            md5,
        });
    }

    Ok(records)
}

fn bucket_index_record_matches_candidate(
    record: &BucketIndexRecord,
    candidate: &CandidateChunkRecord,
) -> bool {
    record.logical_size == candidate.logical_size
        && record.original_size == candidate.logical_size
        && record.md5 == candidate.md5
}

fn read_vendor_prepared_logical_stream_chunk(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    resolved: &ResolvedChunkRef,
    logical_offset: u64,
    candidate_window: &CandidateChunkWindow,
) -> Result<Option<Vec<u8>>> {
    if !matches!(resolved.flags, 0x28 | 0x2A) {
        return Ok(None);
    }
    if resolved
        .compression_type
        .is_some_and(|compression_type| compression_type != 0)
    {
        return Ok(None);
    }

    let Some(stream_base_offset) =
        u64::from(resolved.index_entry.bucket_offset).checked_sub(logical_offset)
    else {
        return Ok(None);
    };
    let bucket_offset = stream_base_offset
        .checked_add(logical_offset)
        .wrap_err("vendor prepared logical stream offset overflowed")?;
    let bucket_end = bucket_offset
        .checked_add(u64::from(candidate_window.current.logical_size))
        .wrap_err("vendor prepared logical stream end overflowed")?;
    let bucket_path = bucket_data_dir
        .join(resolved.bucket_segment_id.to_string())
        .join(format!("{}.bucket", resolved.bucket_id));
    let Ok(Some(metadata)) = storage.try_metadata(&bucket_path) else {
        return Ok(None);
    };
    if bucket_end > metadata.len() {
        return Ok(None);
    }

    let bytes = read_bucket_chunk_bytes(
        storage,
        bucket_data_dir,
        resolved.bucket_segment_id,
        resolved.bucket_id,
        u32::try_from(bucket_offset)
            .wrap_err("vendor prepared logical stream offset exceeds u32")?,
        candidate_window.current.logical_size,
    )?;
    if Md5::digest(&bytes).as_slice() != candidate_window.current.md5 {
        return Ok(None);
    }

    Ok(Some(bytes))
}

fn read_alternate_stream_chunk_bytes(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    _manifest: &CandidateChunkManifest,
    logical_offset: u64,
    candidate_window: &CandidateChunkWindow,
    plan: &AlternateLogicalStreamPlan,
) -> Result<Option<Vec<u8>>> {
    let bucket_offset = plan
        .stream_base_offset
        .checked_add(logical_offset)
        .wrap_err("alternate logical stream offset overflowed")?;
    let bucket_end = bucket_offset
        .checked_add(u64::from(candidate_window.current.logical_size))
        .wrap_err("alternate logical stream end offset overflowed")?;
    let bucket_path = bucket_data_dir
        .join(plan.bucket_segment_id.to_string())
        .join(format!("{}.bucket", plan.bucket_id));
    {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("alternate_logical_stream_check_bucket_bounds").entered();
        let Ok(Some(metadata)) = storage.try_metadata(&bucket_path) else {
            return Ok(None);
        };
        if bucket_end > metadata.len() {
            return Ok(None);
        }
    }

    let bytes = {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("alternate_logical_stream_read_bucket_bytes").entered();
        read_bucket_chunk_bytes(
            storage,
            bucket_data_dir,
            plan.bucket_segment_id,
            plan.bucket_id,
            u32::try_from(bucket_offset).wrap_err("alternate logical stream offset exceeds u32")?,
            candidate_window.current.logical_size,
        )?
    };
    {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("alternate_logical_stream_verify_md5").entered();
        if Md5::digest(&bytes).as_slice() != candidate_window.current.md5 {
            return Ok(None);
        }
    }

    Ok(Some(bytes))
}

fn is_vendor_prepared_chunk_family(resolved: &ResolvedChunkRef) -> bool {
    resolved.flags != 0
        && resolved
            .compression_type
            .is_none_or(|compression_type| compression_type == 0)
}

fn chunk_might_use_alternate_logical_stream(
    resolved: &ResolvedChunkRef,
    candidate_window: Option<&CandidateChunkWindow>,
) -> bool {
    if is_vendor_prepared_chunk_family(resolved) {
        return true;
    }

    candidate_window
        .is_some_and(|window| !resolved_matches_candidate_record(resolved, &window.current))
}

fn raw_chunk_matches_candidate(
    resolved: &ResolvedChunkRef,
    candidate_window: Option<&CandidateChunkWindow>,
) -> bool {
    candidate_window
        .is_none_or(|window| resolved_matches_candidate_record(resolved, &window.current))
}

fn resolved_matches_candidate_record(
    resolved: &ResolvedChunkRef,
    candidate_record: &CandidateChunkRecord,
) -> bool {
    resolved.index_entry.chunk_size == candidate_record.logical_size
        && resolved.index_entry.original_size == candidate_record.logical_size
        && resolved.index_entry.checksum == candidate_record.md5
}

fn format_chunk_transform_context(resolved: &ResolvedChunkRef) -> String {
    let mut parts = vec![format!("flags=0x{:02X}", resolved.flags)];

    if let Some(version_id) = resolved.version_id {
        parts.push(format!("version_id={version_id}"));
    }

    if let Some(compression_type) = resolved.compression_type {
        parts.push(format!("compression_type={compression_type}"));
    }

    parts.join(" ")
}

fn format_candidate_transform_context(candidate_window: Option<&CandidateChunkWindow>) -> String {
    let Some(hint) = candidate_window.and_then(CandidateChunkWindow::vendor_prepared_chunk_hint)
    else {
        return String::new();
    };

    let mut seed_hex = String::with_capacity(hint.aux_md5_seed.len() * 2);
    for byte in &hint.aux_md5_seed {
        let _ = write!(seed_hex, "{byte:02x}");
    }
    format!(
        " candidate_logical_size={} candidate_prepared_size={} candidate_crc32=0x{:08x} candidate_aux_md5_seed={seed_hex}",
        hint.logical_size, hint.prepared_size, hint.crc32,
    )
}

fn vendor_prepared_chunk_hint_for_resolved(
    resolved: &ResolvedChunkRef,
    candidate_window: Option<&CandidateChunkWindow>,
) -> Option<VendorPreparedChunkHint> {
    if !matches!(resolved.flags, 0x28 | 0x2A) {
        return None;
    }

    if resolved
        .compression_type
        .is_some_and(|compression_type| compression_type != 0)
    {
        return None;
    }

    candidate_window.and_then(CandidateChunkWindow::vendor_prepared_chunk_hint)
}

fn chunk_requires_transform(resolved: &ResolvedChunkRef) -> bool {
    if let Some(compression_type) = resolved.compression_type {
        return compression_type != 0;
    }

    matches!(resolved.flags, 0x01 | 0x1D | 0x28 | 0x2A | 0x6A | 0xC7)
        || (resolved.flags == 0
            && resolved.index_entry.chunk_size != resolved.index_entry.original_size)
}

fn try_lz4_transform(
    raw_chunk_bytes: &[u8],
    original_size: u32,
    candidate_window: Option<&CandidateChunkWindow>,
    ext_dict: &[u8],
) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("try_lz4_transform").entered();

    let mut expected_sizes = Vec::with_capacity(2);
    if let Some(record) = candidate_window.map(|window| &window.current) {
        expected_sizes.push(record.logical_size);
    }
    if !expected_sizes.contains(&original_size) {
        expected_sizes.push(original_size);
    }

    for expected_size in expected_sizes {
        for skip in 0..=32.min(raw_chunk_bytes.len()) {
            let candidate = &raw_chunk_bytes[skip..];
            if let Ok(bytes) = decompress(candidate, usize::try_from(expected_size)?)
                && candidate_bytes_match(candidate_window, &bytes)?
            {
                return Ok(bytes);
            }

            let mut size_prefixed = Vec::with_capacity(4 + candidate.len());
            size_prefixed.extend_from_slice(&expected_size.to_le_bytes());
            size_prefixed.extend_from_slice(candidate);
            if let Ok(bytes) = decompress_size_prepended(&size_prefixed)
                && candidate_bytes_match(candidate_window, &bytes)?
            {
                return Ok(bytes);
            }

            if !ext_dict.is_empty()
                && let Ok(bytes) =
                    decompress_with_dict(candidate, usize::try_from(expected_size)?, ext_dict)
                && candidate_bytes_match(candidate_window, &bytes)?
            {
                return Ok(bytes);
            }
        }
    }

    bail!("no supported LZ4 framing matched the raw chunk bytes")
}

fn candidate_bytes_match(
    candidate_window: Option<&CandidateChunkWindow>,
    bytes: &[u8],
) -> Result<bool> {
    let Some(record) = candidate_window.map(|window| &window.current) else {
        return Ok(true);
    };

    if bytes.len() != usize::try_from(record.logical_size)? {
        return Ok(false);
    }

    let digest = Md5::digest(bytes);
    Ok(digest.as_slice() == record.md5)
}

fn is_known_image_path(path: &VirtualPath) -> bool {
    path.file_name().is_some_and(|name| {
        name.rsplit_once('.').is_some_and(|(_, extension)| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "bmp" | "gif" | "jpeg" | "jpg" | "png" | "tif" | "tiff" | "webp"
            )
        })
    })
}

fn looks_like_image_header(path: &VirtualPath, bytes: &[u8]) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let ext = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "bmp" => bytes.starts_with(b"BM"),
        "tif" | "tiff" => bytes.starts_with(b"II*") || bytes.starts_with(b"MM\0*"),
        "webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        _ => looks_like_any_image_header(bytes),
    }
}

fn looks_like_any_image_header(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(b"BM")
        || bytes.starts_with(b"II*")
        || bytes.starts_with(b"MM\0*")
        || (bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
}

fn copy_continuation_blocks<W: Write>(
    file_chunk_index_dir: &Path,
    copy_state: &mut CopyState<'_, W>,
    mut remaining: u64,
    continuation: FileChunkContinuation,
) -> Result<u64> {
    let mut current_continuation = Some(continuation);
    while remaining != 0 {
        copy_state.check_cancelled()?;

        let Some(continuation) = current_continuation.take() else {
            break;
        };

        let continuation_offset = continuation.table_offset + continuation.table_prefix_bytes;
        if has_shard_at_offset(
            copy_state.storage,
            file_chunk_index_dir,
            continuation_offset,
        ) {
            remaining = {
                #[cfg(feature = "tracy")]
                let _span = debug_span!("copy_file_chunk_continuation_block").entered();
                copy_file_chunk_continuation_block(
                    file_chunk_index_dir,
                    copy_state,
                    remaining,
                    continuation_offset,
                    &mut current_continuation,
                )?
            };
            continue;
        }

        if has_shard_at_offset(
            copy_state.storage,
            copy_state.chunk_index_dir,
            continuation_offset,
        ) {
            remaining = {
                #[cfg(feature = "tracy")]
                let _span = debug_span!("copy_chunk_index_descriptor_run").entered();
                copy_chunk_index_descriptor_run(copy_state, remaining, continuation_offset)?
            };
            continue;
        }

        bail!(
            "Continuation target {} does not exist in {} or {}",
            continuation_offset,
            file_chunk_index_dir.display(),
            copy_state.chunk_index_dir.display(),
        );
    }

    Ok(remaining)
}

fn copy_file_chunk_continuation_block<W: Write>(
    file_chunk_index_dir: &Path,
    copy_state: &mut CopyState<'_, W>,
    mut remaining: u64,
    continuation_offset: u64,
    current_continuation: &mut Option<FileChunkContinuation>,
) -> Result<u64> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("copy_file_chunk_continuation_block_entries").entered();

    let continuation_encoding = detect_continuation_entry_encoding(
        copy_state.storage,
        file_chunk_index_dir,
        continuation_offset,
    )?;
    let mut entry_offset = continuation_offset;
    let mut entries_read = 0_u64;

    loop {
        copy_state.check_cancelled()?;
        let remaining_before = remaining;

        let entry = read_continuation_chunk_ref_entry(
            copy_state.storage,
            file_chunk_index_dir,
            entry_offset,
            continuation_encoding,
        )?;
        let resolved = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("resolve_aux_chunk_ref").entered();
            resolve_aux_chunk_ref(
                copy_state.storage,
                copy_state.chunk_index_dir,
                copy_state.bucket_data_dir,
                entry.chunk_ref,
            )?
        };
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(copy_state, remaining, entry.chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
        entries_read += 1;
        debug!(
            source = %copy_state.source.render(),
            continuation_offset,
            entry_offset,
            chunk_ref = entry.chunk_ref,
            entries_read,
            remaining_before,
            remaining_after = remaining,
            next_entry_offset = entry.next_entry_offset,
            has_next_continuation = entry.next_continuation.is_some(),
            "Copied file-chunk continuation entry"
        );
        if remaining == 0 {
            break;
        }

        if remaining == remaining_before {
            bail!(
                "Copy for {} made no progress at continuation entry {} referencing chunk {} with {} bytes remaining",
                copy_state.source.render(),
                entry_offset,
                entry.chunk_ref,
                remaining,
            );
        }

        entry_offset = entry.next_entry_offset;
        if let Some(next_continuation) = entry.next_continuation {
            *current_continuation = Some(next_continuation);
            break;
        }
    }

    Ok(remaining)
}

fn copy_chunk_index_descriptor_run<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    mut remaining: u64,
    mut chunk_ref: u64,
) -> Result<u64> {
    let mut descriptors_read = 0_u64;
    while remaining != 0 {
        let remaining_before = remaining;
        let resolved = resolve_chunk_ref_cancellable(
            copy_state.storage,
            copy_state.chunk_index_dir,
            copy_state.bucket_data_dir,
            chunk_ref,
            || (copy_state.should_cancel)(),
        )?;
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(copy_state, remaining, chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
        descriptors_read += 1;
        debug!(
            source = %copy_state.source.render(),
            chunk_ref,
            descriptors_read,
            remaining_before,
            remaining_after = remaining,
            "Copied chunk-index descriptor-run entry"
        );
        if remaining == remaining_before {
            bail!(
                "Copy for {} made no progress at descriptor-run chunk ref {} with {} bytes remaining",
                copy_state.source.render(),
                chunk_ref,
                remaining,
            );
        }
        chunk_ref += 29;
    }

    Ok(remaining)
}

fn resolve_destination_path(
    archive: &BackupArchive,
    source: &VirtualPath,
    destination: &Path,
) -> Result<PathBuf> {
    let absolute_destination = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        std::env::current_dir()
            .wrap_err("Failed to resolve current working directory")?
            .join(destination)
    };
    let canonical_backup_root = archive
        .backup_root()
        .canonicalize()
        .wrap_err_with(|| format!("Failed to canonicalize {}", archive.backup_root().display()))?;
    if absolute_destination.starts_with(&canonical_backup_root) {
        bail!(
            "Refusing to copy into the backup root: {}",
            absolute_destination.display()
        );
    }

    let Some(source_name) = source.file_name() else {
        bail!("Cannot copy the virtual root");
    };

    if absolute_destination.is_dir() {
        return Ok(absolute_destination.join(source_name));
    }

    Ok(absolute_destination)
}

#[cfg(test)]
mod tests {
    use super::AlternateStreamIndexCache;
    use super::CandidateChunkWindow;
    use super::CopyState;
    use super::VendorPreparedChunkHint;
    use super::looks_like_image_header;
    use super::transform_chunk_bytes;
    use super::write_resolved_chunk;
    use crate::hyper::BucketIndexEntry;
    use crate::hyper::VirtualPath;
    use crate::hyper::index::ResolvedChunkRef;
    use crate::hyper::sqlite::CandidateChunkManifest;
    use crate::hyper::sqlite::CandidateChunkManifestSource;
    use crate::hyper::sqlite::CandidateChunkRecord;
    use crate::hyper::storage::BackupStorage;
    use lz4_flex::block::compress;
    use lz4_flex::block::compress_prepend_size;
    use md5::Digest;
    use md5::Md5;

    #[test]
    fn flagged_chunks_fail_before_raw_copy() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");
        let raw_chunk = [1_u8, 2, 3, 4, 5, 6, 7, 8];
        std::fs::write(bucket_segment_dir.join("24.bucket"), raw_chunk)
            .expect("bucket file should be written");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: 8,
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x6A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: Md5::digest(raw_chunk).into(),
                trailer: None,
            },
        };

        let error = write_resolved_chunk(&mut copy_state, 8, 24, &resolved)
            .expect_err("flagged chunk should fail before copying raw bytes");
        assert!(
            error
                .to_string()
                .contains("Unsupported transformed chunk in /docs/example.bin")
        );
        drop(copy_state);
        assert!(output.is_empty());
    }

    #[test]
    fn flagged_0x2a_failure_includes_adjacent_manifest_aux_seed() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");
        let raw_chunk = [1_u8, 2, 3, 4, 5, 6, 7, 8];
        std::fs::write(bucket_segment_dir.join("24.bucket"), raw_chunk)
            .expect("bucket file should be written");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let current = CandidateChunkRecord {
            md5: [0x11; 16],
            flags: 1,
            logical_size: 0x1E83,
            chunk_ref: 24,
            next_logical_size: 0x1CFA,
            crc32: 0xE5E6_4E4A,
        };
        let next = CandidateChunkRecord {
            md5: [
                0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A, 0xA1,
                0x75, 0xED,
            ],
            flags: 1,
            logical_size: 0x1CFA,
            chunk_ref: 25,
            next_logical_size: 0x1CE7,
            crc32: 0x371D_B562,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::from(current.logical_size),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current, next],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x2A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: Md5::digest(raw_chunk).into(),
                trailer: None,
            },
        };

        let error = write_resolved_chunk(&mut copy_state, 8, 24, &resolved)
            .expect_err("0x2A chunk should still fail before algorithm support lands");
        assert!(
            error
                .to_string()
                .contains("candidate_logical_size=7811 candidate_prepared_size=7418")
        );
        assert!(error.to_string().contains("candidate_crc32=0xe5e64e4a"));
        assert!(
            error
                .to_string()
                .contains("vendor-prepared chunk path detected but unsupported")
        );
        assert!(
            error
                .to_string()
                .contains("candidate_aux_md5_seed=667b9eff8f9b300a64b90a407aa175ed")
        );
        drop(copy_state);
        assert!(output.is_empty());
    }

    #[test]
    fn flagged_0x28_failure_includes_vendor_prepared_context() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");
        let raw_chunk = [1_u8, 2, 3, 4, 5, 6, 7, 8];
        std::fs::write(bucket_segment_dir.join("24.bucket"), raw_chunk)
            .expect("bucket file should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let current = CandidateChunkRecord {
            md5: [0x22; 16],
            flags: 1,
            logical_size: 7407,
            chunk_ref: 24,
            next_logical_size: 7475,
            crc32: 0x5768_4903,
        };
        let next = CandidateChunkRecord {
            md5: [0x33; 16],
            flags: 1,
            logical_size: 7475,
            chunk_ref: 25,
            next_logical_size: 0,
            crc32: 0,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::from(current.logical_size),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current, next],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x28,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: Md5::digest(raw_chunk).into(),
                trailer: None,
            },
        };

        let error = write_resolved_chunk(&mut copy_state, 8, 24, &resolved)
            .expect_err("0x28 chunk should fail through vendor-prepared path");
        assert!(
            error
                .to_string()
                .contains("candidate_logical_size=7407 candidate_prepared_size=7475")
        );
        assert!(error.to_string().contains("candidate_crc32=0x57684903"));
        assert!(
            error
                .to_string()
                .contains("vendor-prepared chunk path detected but unsupported")
        );
        drop(copy_state);
        assert!(output.is_empty());
    }

    #[test]
    fn flagged_chunks_can_lz4_transform_into_image_bytes() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let raw_chunk = compressed[4..].to_vec();
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x6A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: u32::try_from(jpegish.len()).expect("len fits u32"),
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(jpegish.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            None,
        )
        .expect("lz4 transform should succeed for flagged chunk");
        assert_eq!(transformed, jpegish);
        assert!(looks_like_image_header(&source, &transformed));
    }

    #[test]
    fn flagged_chunks_can_lz4_transform_raw_block_into_image_bytes() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let raw_chunk = compress(&jpegish);
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x01,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: u32::try_from(jpegish.len()).expect("len fits u32"),
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(jpegish.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            None,
        )
        .expect("raw-block lz4 transform should succeed for flagged chunk");
        assert_eq!(transformed, jpegish);
        assert!(looks_like_image_header(&source, &transformed));
    }

    #[test]
    fn flagged_chunks_can_lz4_transform_after_small_prefix() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let mut raw_chunk = vec![0x6A, 0x00, 0x14];
        raw_chunk.extend_from_slice(&compressed[4..]);
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x6A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: u32::try_from(jpegish.len()).expect("len fits u32"),
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(jpegish.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            None,
        )
        .expect("lz4 transform should succeed after skipping a small prefix");
        assert_eq!(transformed, jpegish);
        assert!(looks_like_image_header(&source, &transformed));
    }

    #[test]
    fn flagged_chunks_can_use_candidate_logical_size_for_lz4() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let raw_chunk = compressed[4..].to_vec();
        let candidate_record = CandidateChunkRecord {
            md5: Md5::digest(&jpegish).into(),
            flags: 1,
            logical_size: u32::try_from(jpegish.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: 0,
            crc32: 0,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![candidate_record.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x6A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: 1,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(jpegish.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: candidate_record.clone(),
                next: None,
            }),
        )
        .expect("candidate logical size should allow lz4 transform");
        assert_eq!(transformed, jpegish);
    }

    #[test]
    fn flagged_chunks_can_lz4_transform_with_previous_output_dict() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let dict = vec![b'A'; 64];
        let expected = b"AAAAAAHELLO-DELTA".to_vec();
        let mut raw_chunk = vec![0x02, 0x06, 0x00, 0xB0];
        raw_chunk.extend_from_slice(b"HELLO-DELTA");
        let candidate_record = CandidateChunkRecord {
            md5: Md5::digest(&expected).into(),
            flags: 1,
            logical_size: u32::try_from(expected.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: 0,
            crc32: 0,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(expected.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![candidate_record.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: dict.clone(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x2A,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: 1,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(expected.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: candidate_record.clone(),
                next: None,
            }),
        )
        .expect("dependent lz4 block should decode with external dictionary");
        assert_eq!(transformed, expected);
    }

    #[test]
    fn next_candidate_window_exposes_adjacent_record_metadata() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let current = CandidateChunkRecord {
            md5: [0x11; 16],
            flags: 1,
            logical_size: 0x1E83,
            chunk_ref: 0xA5_28_BF_FE,
            next_logical_size: 0x1CFA,
            crc32: 0xE5E6_4E4A,
        };
        let next = CandidateChunkRecord {
            md5: [
                0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A, 0xA1,
                0x75, 0xED,
            ],
            flags: 1,
            logical_size: 0x1CFA,
            chunk_ref: 0xA5_28_C0_1B,
            next_logical_size: 0x1CE7,
            crc32: 0x371D_B562,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::from(current.logical_size + next.logical_size),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };

        let window = copy_state
            .next_candidate_window(current.chunk_ref)
            .expect("first record should resolve");

        assert_eq!(window.record_index, 0);
        assert_eq!(window.current, current);
        assert_eq!(window.next, Some(next));
    }

    #[test]
    fn file_indirected_manifest_consumes_candidate_windows_sequentially() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let current = CandidateChunkRecord {
            md5: [0x11; 16],
            flags: 1,
            logical_size: 0x100,
            chunk_ref: 0x0102_0304,
            next_logical_size: 0x200,
            crc32: 0x1234_5678,
        };
        let next = CandidateChunkRecord {
            md5: [0x22; 16],
            flags: 1,
            logical_size: 0x200,
            chunk_ref: 0x0102_0321,
            next_logical_size: 0,
            crc32: 0x9ABC_DEF0,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::from(current.logical_size + next.logical_size),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::FileIndirection,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };

        let first = copy_state
            .next_candidate_window(0xDEAD_BEEF)
            .expect("file-indirected manifest should use sequential first window");
        let second = copy_state
            .next_candidate_window(0xFEED_FACE)
            .expect("file-indirected manifest should use sequential second window");

        assert_eq!(first.record_index, 0);
        assert_eq!(first.current, current);
        assert_eq!(second.record_index, 1);
        assert_eq!(second.current, next);
    }

    #[test]
    fn file_indirected_manifest_uses_candidate_chunk_ref_bytes() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let bucket_segment_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let expected = b"hello from file indirection";
        let candidate_raw = compress(expected);
        std::fs::write(bucket_segment_dir.join("24.bucket"), &candidate_raw)
            .expect("candidate bucket file should be written");
        std::fs::write(
            bucket_segment_dir.join("99.bucket"),
            [0xAA, 0xBB, 0xCC, 0xDD],
        )
        .expect("primary bucket file should be written");

        let mut bucket24_index = vec![0_u8; 28];
        bucket24_index[0..4].copy_from_slice(
            &(u32::try_from(candidate_raw.len()).expect("len fits u32")).to_be_bytes(),
        );
        bucket24_index[4..8].copy_from_slice(&0_u32.to_be_bytes());
        bucket24_index[8..12]
            .copy_from_slice(&(u32::try_from(expected.len()).expect("len fits u32")).to_be_bytes());
        let candidate_checksum: [u8; 16] = Md5::digest(&candidate_raw).into();
        bucket24_index[12..28].copy_from_slice(&candidate_checksum);
        std::fs::write(bucket_segment_dir.join("24.index"), &bucket24_index)
            .expect("candidate index file should be written");

        let mut chunk_index_bytes = vec![0_u8; 29];
        chunk_index_bytes[0..4].copy_from_slice(&24_u32.to_be_bytes());
        chunk_index_bytes[4] = 0x01;
        chunk_index_bytes[5..9].copy_from_slice(&0_u32.to_be_bytes());
        std::fs::write(chunk_index_dir.join("0.idx"), &chunk_index_bytes)
            .expect("chunk index shard should be written");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(expected.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::FileIndirection,
                records: vec![CandidateChunkRecord {
                    md5: Md5::digest(expected).into(),
                    flags: 1,
                    logical_size: u32::try_from(expected.len()).expect("len fits u32"),
                    chunk_ref: 0,
                    next_logical_size: 0,
                    crc32: 0,
                }],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 99,
            flags: 0xC7,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: 4,
                bucket_offset: 0,
                original_size: 4,
                checksum: Md5::digest([0xAA, 0xBB, 0xCC, 0xDD]).into(),
                trailer: None,
            },
        };

        let remaining = write_resolved_chunk(
            &mut copy_state,
            u64::try_from(expected.len()).expect("len fits u64"),
            0xDEAD_BEEF,
            &resolved,
        )
        .expect("file-indirected manifest should read from its own candidate chunk refs");

        assert_eq!(remaining, 0);
        drop(copy_state);
        assert_eq!(output, expected);
    }

    #[test]
    fn candidate_window_derives_vendor_prepared_chunk_hint_from_adjacent_record() {
        let window = CandidateChunkWindow {
            record_index: 0,
            current: CandidateChunkRecord {
                md5: [0x11; 16],
                flags: 1,
                logical_size: 0x1E83,
                chunk_ref: 0xA5_28_BF_FE,
                next_logical_size: 0x1CFA,
                crc32: 0xE5E6_4E4A,
            },
            next: Some(CandidateChunkRecord {
                md5: [
                    0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A,
                    0xA1, 0x75, 0xED,
                ],
                flags: 1,
                logical_size: 0x1CFA,
                chunk_ref: 0xA5_28_C0_1B,
                next_logical_size: 0x1CE7,
                crc32: 0x371D_B562,
            }),
        };

        assert_eq!(
            window.vendor_prepared_chunk_hint(),
            Some(VendorPreparedChunkHint {
                logical_size: 0x1E83,
                prepared_size: 0x1CFA,
                crc32: 0xE5E6_4E4A,
                aux_md5_seed: [
                    0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40, 0x7A,
                    0xA1, 0x75, 0xED,
                ],
            })
        );
    }

    #[test]
    fn candidate_window_ignores_adjacent_hint_when_sizes_do_not_link() {
        let window = CandidateChunkWindow {
            record_index: 0,
            current: CandidateChunkRecord {
                md5: [0x11; 16],
                flags: 1,
                logical_size: 0x1E83,
                chunk_ref: 0xA5_28_BF_FE,
                next_logical_size: 0x1CFA,
                crc32: 0xE5E6_4E4A,
            },
            next: Some(CandidateChunkRecord {
                md5: [0x22; 16],
                flags: 1,
                logical_size: 0x1CFB,
                chunk_ref: 0xA5_28_C0_1B,
                next_logical_size: 0x1CE7,
                crc32: 0x371D_B562,
            }),
        };

        assert_eq!(window.vendor_prepared_chunk_hint(), None);
    }

    #[test]
    fn vendor_prepared_chunks_can_read_from_alternate_logical_stream() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("12");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let current_bytes = b"JPEG-CHUNK-0".to_vec();
        let next_bytes = b"JPEG-CHUNK-1".to_vec();
        let stream_base_offset = 0x120_u32;
        let current = CandidateChunkRecord {
            md5: Md5::digest(&current_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(current_bytes.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            crc32: 0xE5E6_4E4A,
        };
        let next = CandidateChunkRecord {
            md5: Md5::digest(&next_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            chunk_ref: 25,
            next_logical_size: 0,
            crc32: 0x371D_B562,
        };

        let mut bucket_bytes = vec![0_u8; usize::try_from(stream_base_offset).expect("fits usize")];
        bucket_bytes.extend_from_slice(&current_bytes);
        bucket_bytes.extend_from_slice(&next_bytes);
        std::fs::write(bucket_segment_dir.join("1112.bucket"), bucket_bytes)
            .expect("bucket file should be written");

        let mut index_bytes = Vec::new();
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&stream_base_offset.to_be_bytes());
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&current.md5);
        index_bytes.extend_from_slice(&0x1111_1111_u32.to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&(stream_base_offset + current.logical_size).to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&next.md5);
        index_bytes.extend_from_slice(&0x2222_2222_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("1112.index"), index_bytes)
            .expect("index file should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(current_bytes.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 1,
            bucket_id: 20,
            flags: 0x2A,
            version_id: None,
            compression_type: Some(0),
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(current_bytes.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: current.clone(),
                next: Some(next.clone()),
            }),
        )
        .expect("alternate logical stream resolution should succeed");

        assert_eq!(transformed, current_bytes);
        assert_eq!(
            copy_state.alternate_stream_plan,
            Some(super::AlternateLogicalStreamPlan {
                bucket_segment_id: 12,
                bucket_id: 1112,
                stream_base_offset: u64::from(stream_base_offset),
            })
        );
    }

    #[test]
    fn raw_chunks_can_read_from_alternate_logical_stream_when_candidate_md5_differs() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("12");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let current_bytes = b"JPEG-RAW-CHUNK-0".to_vec();
        let next_bytes = b"JPEG-RAW-CHUNK-1".to_vec();
        let stream_base_offset = 0x120_u32;
        let current = CandidateChunkRecord {
            md5: Md5::digest(&current_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(current_bytes.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            crc32: 0x0102_0304,
        };
        let next = CandidateChunkRecord {
            md5: Md5::digest(&next_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            chunk_ref: 25,
            next_logical_size: 0,
            crc32: 0x0506_0708,
        };

        let mut bucket_bytes = vec![0_u8; usize::try_from(stream_base_offset).expect("fits usize")];
        bucket_bytes.extend_from_slice(&current_bytes);
        bucket_bytes.extend_from_slice(&next_bytes);
        std::fs::write(bucket_segment_dir.join("3333.bucket"), bucket_bytes)
            .expect("bucket file should be written");

        let mut index_bytes = Vec::new();
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&stream_base_offset.to_be_bytes());
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&current.md5);
        index_bytes.extend_from_slice(&0x1111_1111_u32.to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&(stream_base_offset + current.logical_size).to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&next.md5);
        index_bytes.extend_from_slice(&0x2222_2222_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("3333.index"), index_bytes)
            .expect("index file should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(current_bytes.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 1,
            bucket_id: 20,
            flags: 0x00,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: current.logical_size,
                bucket_offset: 0,
                original_size: current.logical_size,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(current_bytes.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: current.clone(),
                next: Some(next.clone()),
            }),
        )
        .expect("alternate logical stream resolution should succeed for raw chunk mismatch");

        assert_eq!(transformed, current_bytes);
        assert_eq!(
            copy_state.alternate_stream_plan,
            Some(super::AlternateLogicalStreamPlan {
                bucket_segment_id: 12,
                bucket_id: 3333,
                stream_base_offset: u64::from(stream_base_offset),
            })
        );
    }

    #[test]
    fn raw_chunks_can_read_from_alternate_logical_stream_when_resolved_size_differs() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("12");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let current_bytes = b"JPEG-RAW-SIZE-MISMATCH-0".to_vec();
        let next_bytes = b"JPEG-RAW-SIZE-MISMATCH-1".to_vec();
        let stream_base_offset = 0x220_u32;
        let current = CandidateChunkRecord {
            md5: Md5::digest(&current_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(current_bytes.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            crc32: 0x1122_3344,
        };
        let next = CandidateChunkRecord {
            md5: Md5::digest(&next_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            chunk_ref: 25,
            next_logical_size: 0,
            crc32: 0x5566_7788,
        };

        let mut bucket_bytes = vec![0_u8; usize::try_from(stream_base_offset).expect("fits usize")];
        bucket_bytes.extend_from_slice(&current_bytes);
        bucket_bytes.extend_from_slice(&next_bytes);
        std::fs::write(bucket_segment_dir.join("4444.bucket"), bucket_bytes)
            .expect("bucket file should be written");

        let mut index_bytes = Vec::new();
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&stream_base_offset.to_be_bytes());
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&current.md5);
        index_bytes.extend_from_slice(&0x1111_1111_u32.to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&(stream_base_offset + current.logical_size).to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&next.md5);
        index_bytes.extend_from_slice(&0x2222_2222_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("4444.index"), index_bytes)
            .expect("index file should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(current_bytes.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 1,
            bucket_id: 20,
            flags: 0x00,
            version_id: None,
            compression_type: None,
            index_entry: BucketIndexEntry {
                chunk_size: current.logical_size - 4,
                bucket_offset: 0,
                original_size: current.logical_size - 4,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(current_bytes.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: current.clone(),
                next: Some(next.clone()),
            }),
        )
        .expect("alternate logical stream resolution should succeed for raw size mismatch");

        assert_eq!(transformed, current_bytes);
        assert_eq!(
            copy_state.alternate_stream_plan,
            Some(super::AlternateLogicalStreamPlan {
                bucket_segment_id: 12,
                bucket_id: 4444,
                stream_base_offset: u64::from(stream_base_offset),
            })
        );
    }

    #[test]
    fn flagged_0x1d_chunks_can_read_from_alternate_logical_stream() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");
        let bucket_segment_dir = bucket_data_dir.join("12");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let current_bytes = b"JPEG-1D-CHUNK-0".to_vec();
        let next_bytes = b"JPEG-1D-CHUNK-1".to_vec();
        let stream_base_offset = 0x240_u32;
        let current = CandidateChunkRecord {
            md5: Md5::digest(&current_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(current_bytes.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            crc32: 0xF475_75B7,
        };
        let next = CandidateChunkRecord {
            md5: Md5::digest(&next_bytes).into(),
            flags: 1,
            logical_size: u32::try_from(next_bytes.len()).expect("len fits u32"),
            chunk_ref: 25,
            next_logical_size: 0,
            crc32: 0x74FF_D168,
        };

        let mut bucket_bytes = vec![0_u8; usize::try_from(stream_base_offset).expect("fits usize")];
        bucket_bytes.extend_from_slice(&current_bytes);
        bucket_bytes.extend_from_slice(&next_bytes);
        std::fs::write(bucket_segment_dir.join("2222.bucket"), bucket_bytes)
            .expect("bucket file should be written");

        let mut index_bytes = Vec::new();
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&stream_base_offset.to_be_bytes());
        index_bytes.extend_from_slice(&current.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&current.md5);
        index_bytes.extend_from_slice(&0x3333_3333_u32.to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&(stream_base_offset + current.logical_size).to_be_bytes());
        index_bytes.extend_from_slice(&next.logical_size.to_be_bytes());
        index_bytes.extend_from_slice(&next.md5);
        index_bytes.extend_from_slice(&0x4444_4444_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("2222.index"), index_bytes)
            .expect("index file should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(current_bytes.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![current.clone(), next.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 1,
            bucket_id: 20,
            flags: 0x1D,
            version_id: None,
            compression_type: Some(0),
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(current_bytes.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: current.clone(),
                next: Some(next.clone()),
            }),
        )
        .expect("alternate logical stream resolution should succeed for 0x1D chunks");

        assert_eq!(transformed, current_bytes);
        assert_eq!(
            copy_state.alternate_stream_plan,
            Some(super::AlternateLogicalStreamPlan {
                bucket_segment_id: 12,
                bucket_id: 2222,
                stream_base_offset: u64::from(stream_base_offset),
            })
        );
    }

    #[test]
    fn chunks_with_explicit_zero_compression_type_stay_raw_even_when_flags_are_set() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let raw_chunk = vec![1_u8, 2, 3, 4, 5, 6, 7, 8];
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(raw_chunk.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 0,
            bucket_id: 24,
            flags: 0x6A,
            version_id: Some(7),
            compression_type: Some(0),
            index_entry: BucketIndexEntry {
                chunk_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                bucket_offset: 0,
                original_size: u32::try_from(raw_chunk.len()).expect("len fits u32"),
                checksum: Md5::digest(&raw_chunk).into(),
                trailer: None,
            },
        };

        let transformed = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(raw_chunk.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            None,
        )
        .expect("explicit cType=0 should bypass transform heuristics");

        assert_eq!(transformed, raw_chunk);
    }

    #[test]
    fn alternate_logical_stream_plan_rebuilds_after_cached_plan_stops_matching() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
        let bucket_segment_dir = bucket_data_dir.join("12");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");
        let storage = BackupStorage::open(temp_dir.path()).expect("storage should open");

        let chunk0 = b"JPEG-SEG-A-0".to_vec();
        let chunk1 = b"JPEG-SEG-A-1".to_vec();
        let chunk2 = b"JPEG-SEG-B-2".to_vec();
        let chunk3 = b"JPEG-SEG-B-3".to_vec();
        let prefix2 = u32::try_from(chunk0.len() + chunk1.len()).expect("len fits u32");

        let rec0 = CandidateChunkRecord {
            md5: Md5::digest(&chunk0).into(),
            flags: 1,
            logical_size: u32::try_from(chunk0.len()).expect("len fits u32"),
            chunk_ref: 24,
            next_logical_size: u32::try_from(chunk1.len()).expect("len fits u32"),
            crc32: 0x1111_1111,
        };
        let rec1 = CandidateChunkRecord {
            md5: Md5::digest(&chunk1).into(),
            flags: 1,
            logical_size: u32::try_from(chunk1.len()).expect("len fits u32"),
            chunk_ref: 25,
            next_logical_size: u32::try_from(chunk2.len()).expect("len fits u32"),
            crc32: 0x2222_2222,
        };
        let rec2 = CandidateChunkRecord {
            md5: Md5::digest(&chunk2).into(),
            flags: 1,
            logical_size: u32::try_from(chunk2.len()).expect("len fits u32"),
            chunk_ref: 26,
            next_logical_size: u32::try_from(chunk3.len()).expect("len fits u32"),
            crc32: 0x3333_3333,
        };
        let rec3 = CandidateChunkRecord {
            md5: Md5::digest(&chunk3).into(),
            flags: 1,
            logical_size: u32::try_from(chunk3.len()).expect("len fits u32"),
            chunk_ref: 27,
            next_logical_size: 0,
            crc32: 0x4444_4444,
        };

        let base_a = 0x40_u32;
        let mut bucket_a = vec![0_u8; usize::try_from(base_a).expect("fits usize")];
        bucket_a.extend_from_slice(&chunk0);
        bucket_a.extend_from_slice(&chunk1);
        std::fs::write(bucket_segment_dir.join("1112.bucket"), bucket_a)
            .expect("bucket A should be written");

        let mut index_a = Vec::new();
        index_a.extend_from_slice(&rec0.logical_size.to_be_bytes());
        index_a.extend_from_slice(&base_a.to_be_bytes());
        index_a.extend_from_slice(&rec0.logical_size.to_be_bytes());
        index_a.extend_from_slice(&rec0.md5);
        index_a.extend_from_slice(&0xAAAA_AAAA_u32.to_be_bytes());
        index_a.extend_from_slice(&rec1.logical_size.to_be_bytes());
        index_a.extend_from_slice(&(base_a + rec0.logical_size).to_be_bytes());
        index_a.extend_from_slice(&rec1.logical_size.to_be_bytes());
        index_a.extend_from_slice(&rec1.md5);
        index_a.extend_from_slice(&0xBBBB_BBBB_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("1112.index"), index_a)
            .expect("index A should be written");

        let base_b = 0x180_u32;
        let mut bucket_b = vec![0_u8; usize::try_from(base_b + prefix2).expect("fits usize")];
        bucket_b.extend_from_slice(&chunk2);
        bucket_b.extend_from_slice(&chunk3);
        std::fs::write(bucket_segment_dir.join("1173.bucket"), bucket_b)
            .expect("bucket B should be written");

        let mut index_b = Vec::new();
        index_b.extend_from_slice(&rec2.logical_size.to_be_bytes());
        index_b.extend_from_slice(&(base_b + prefix2).to_be_bytes());
        index_b.extend_from_slice(&rec2.logical_size.to_be_bytes());
        index_b.extend_from_slice(&rec2.md5);
        index_b.extend_from_slice(&0xCCCC_CCCC_u32.to_be_bytes());
        index_b.extend_from_slice(&rec3.logical_size.to_be_bytes());
        index_b.extend_from_slice(&(base_b + prefix2 + rec2.logical_size).to_be_bytes());
        index_b.extend_from_slice(&rec3.logical_size.to_be_bytes());
        index_b.extend_from_slice(&rec3.md5);
        index_b.extend_from_slice(&0xDDDD_DDDD_u32.to_be_bytes());
        std::fs::write(bucket_segment_dir.join("1173.index"), index_b)
            .expect("index B should be written");

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            storage: &storage,
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(chunk0.len() + chunk1.len() + chunk2.len() + chunk3.len())
                .expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                source: CandidateChunkManifestSource::Direct,
                records: vec![rec0.clone(), rec1.clone(), rec2.clone(), rec3.clone()],
            }),
            next_candidate_record_index: 0,
            next_candidate_logical_offset: 0,
            alternate_stream_plan: None,
            alternate_stream_index: AlternateStreamIndexCache::default(),

            lz4_dict: Vec::new(),
            output: &mut output,
            should_cancel: Box::new(|| false),
        };
        let resolved = ResolvedChunkRef {
            bucket_segment_id: 1,
            bucket_id: 20,
            flags: 0x2A,
            version_id: None,
            compression_type: Some(0),
            index_entry: BucketIndexEntry {
                chunk_size: 8,
                bucket_offset: 0,
                original_size: 8,
                checksum: [0_u8; 16],
                trailer: None,
            },
        };
        let chunk0_bytes = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(chunk0.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 0,
                current: rec0.clone(),
                next: Some(rec1.clone()),
            }),
        )
        .expect("first alternate stream chunk should resolve");
        let chunk1_bytes = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(chunk1.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 1,
                current: rec1.clone(),
                next: Some(rec2.clone()),
            }),
        )
        .expect("second alternate stream chunk should reuse first plan");
        let chunk2_bytes = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(chunk2.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 2,
                current: rec2.clone(),
                next: Some(rec3.clone()),
            }),
        )
        .expect("third alternate stream chunk should rebuild plan");
        let chunk3_bytes = transform_chunk_bytes(
            &mut copy_state,
            u64::try_from(chunk3.len()).expect("len fits u64"),
            &resolved,
            b"UNUSEDRAW",
            Some(&CandidateChunkWindow {
                record_index: 3,
                current: rec3.clone(),
                next: None,
            }),
        )
        .expect("fourth alternate stream chunk should reuse rebuilt plan");

        assert_eq!(chunk0_bytes, chunk0);
        assert_eq!(chunk1_bytes, chunk1);
        assert_eq!(chunk2_bytes, chunk2);
        assert_eq!(chunk3_bytes, chunk3);
        assert_eq!(
            copy_state.alternate_stream_plan,
            Some(super::AlternateLogicalStreamPlan {
                bucket_segment_id: 12,
                bucket_id: 1173,
                stream_base_offset: u64::from(base_b),
            })
        );
    }
}
