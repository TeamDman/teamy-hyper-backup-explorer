use crate::hyper::archive::BackupArchive;
use crate::hyper::BucketIndexEntry;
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
use crate::hyper::index::resolve_chunk_ref;
use crate::hyper::sqlite::CandidateChunkManifest;
use crate::hyper::sqlite::CandidateChunkManifestSource;
use crate::hyper::sqlite::CandidateChunkRecord;
use crate::hyper::sqlite::load_candidate_chunk_manifest;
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
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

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
    )?;

    Ok(final_destination)
}

/// # Errors
///
/// This function will return an error if the source entry cannot be resolved,
/// if the file format requires unsupported transforms, or if reading fails.
pub fn read_virtual_file_bytes(archive: &BackupArchive, source: &VirtualPath) -> Result<Vec<u8>> {
    let entry = archive.resolve_entry(source)?;
    if entry.kind != EntryKind::File {
        bail!("{} is not a file", source.render());
    }

    let capacity = usize::try_from(entry.size)
        .wrap_err_with(|| format!("{} is too large to buffer in memory", source.render()))?;
    let mut output = Vec::with_capacity(capacity);
    write_virtual_file_to_writer(archive, source, &entry, &mut output, "memory buffer")?;
    Ok(output)
}

fn write_virtual_file_to_writer<W: Write>(
    archive: &BackupArchive,
    source: &VirtualPath,
    entry: &crate::hyper::DirectoryEntry,
    output: &mut W,
    target_label: &str,
) -> Result<u64> {
    if entry.size == 0 {
        return Ok(0);
    }

    let Some(off_virtual_file) = entry.off_virtual_file else {
        bail!(
            "{} does not have an off_virtual_file pointer",
            source.render()
        );
    };

    let virtual_record =
        read_virtual_file_record(archive.virtual_file_index_dir_path(), off_virtual_file)?;
    let file_chunk_index_dir =
        archive.file_chunk_index_dir_for_id(virtual_record.file_chunk_index_id)?;
    let file_chunk_record = read_file_chunk_record(
        file_chunk_index_dir,
        u64::from(virtual_record.file_chunk_offset),
    )?;
    let candidate_manifest = if let Some(name_id) = entry.name_id.as_deref() {
        load_candidate_chunk_manifest(&archive.candidate_chunk_db_path(), name_id)?
    } else {
        None
    };
    let chunk_index_dir = archive.chunk_index_dir();
    let bucket_data_dir = archive.bucket_data_dir();
    let mut remaining = entry.size;
    let mut copy_state = CopyState {
        chunk_index_dir: &chunk_index_dir,
        bucket_data_dir: &bucket_data_dir,
        source,
        initial_size: entry.size,
        target_label,
        candidate_manifest,
        next_candidate_record_index: 0,
        alternate_stream_plan: None,
        lz4_dict: Vec::new(),
        output,
    };

    for chunk_ref in file_chunk_record.chunk_index_refs {
        let resolved = resolve_chunk_ref(
            copy_state.chunk_index_dir,
            copy_state.bucket_data_dir,
            chunk_ref,
        )?;
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(&mut copy_state, remaining, chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
        if remaining == 0 {
            break;
        }
    }

    if remaining != 0
        && let Some(continuation) = file_chunk_record.continuation
    {
        remaining = copy_continuation_blocks(
            file_chunk_index_dir,
            &mut copy_state,
            remaining,
            continuation,
        )?;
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

struct CopyState<'a, W: Write> {
    chunk_index_dir: &'a Path,
    bucket_data_dir: &'a Path,
    source: &'a VirtualPath,
    initial_size: u64,
    target_label: &'a str,
    candidate_manifest: Option<CandidateChunkManifest>,
    next_candidate_record_index: usize,
    alternate_stream_plan: Option<AlternateLogicalStreamPlan>,
    lz4_dict: Vec<u8>,
    output: &'a mut W,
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
    fn next_candidate_window(&mut self, chunk_ref: u64) -> Option<CandidateChunkWindow> {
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

        self.next_candidate_record_index += 1;
        Some(CandidateChunkWindow {
            record_index,
            current,
            next,
        })
    }
}

fn write_resolved_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    chunk_ref: u64,
    resolved: &ResolvedChunkRef,
) -> Result<u64> {
    let candidate_window = copy_state.next_candidate_window(chunk_ref);
    let candidate_chunk = resolve_file_indirected_candidate_chunk(copy_state, candidate_window.as_ref())?;
    let raw_chunk_bytes = match candidate_chunk.as_ref() {
        Some(candidate_chunk) => candidate_chunk.raw_chunk_bytes.clone(),
        None => read_verified_chunk_bytes(copy_state, resolved)?,
    };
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

    let write_len = usize::try_from(remaining.min(u64::try_from(chunk_bytes.len())?))?;
    copy_state
        .output
        .write_all(&chunk_bytes[..write_len])
        .wrap_err_with(|| format!("Failed to write {}", copy_state.target_label))?;
    copy_state.push_lz4_dict_bytes(&chunk_bytes[..write_len]);
    Ok(remaining - u64::try_from(write_len)?)
}

#[derive(Debug, Clone)]
struct CandidateResolvedChunk {
    resolved: ResolvedChunkRef,
    raw_chunk_bytes: Vec<u8>,
}

fn read_verified_chunk_bytes<W: Write>(
    copy_state: &CopyState<'_, W>,
    resolved: &ResolvedChunkRef,
) -> Result<Vec<u8>> {
    let raw_chunk_bytes = read_bucket_chunk_bytes(
        copy_state.bucket_data_dir,
        resolved.bucket_segment_id,
        resolved.bucket_id,
        resolved.index_entry.bucket_offset,
        resolved.index_entry.chunk_size,
    )?;
    let checksum = Md5::digest(&raw_chunk_bytes);
    if checksum.as_slice() != resolved.index_entry.checksum {
        bail!(
            "Chunk checksum mismatch while copying {} from bucket {}/{}",
            copy_state.source.render(),
            resolved.bucket_segment_id,
            resolved.bucket_id,
        );
    }
    Ok(raw_chunk_bytes)
}

fn resolve_file_indirected_candidate_chunk<W: Write>(
    copy_state: &CopyState<'_, W>,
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

    let resolved = match resolve_chunk_ref(
        copy_state.chunk_index_dir,
        copy_state.bucket_data_dir,
        candidate_window.current.chunk_ref,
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
        const MAX_DICT_BYTES: usize = 64 * 1024;
        if self.lz4_dict.len() > MAX_DICT_BYTES {
            let keep_from = self.lz4_dict.len() - MAX_DICT_BYTES;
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
    if let Some(bytes) = try_resolve_alternate_logical_stream_chunk(
        copy_state,
        resolved,
        candidate_window,
    )? {
        return Ok(bytes);
    }

    if !chunk_requires_transform(resolved) {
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

    if candidate_window.is_none() && !is_known_image_path(copy_state.source) {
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
    let Some(candidate_window) = candidate_window else {
        return Ok(None);
    };
    if copy_state
        .candidate_manifest
        .as_ref()
        .is_some_and(|manifest| manifest.source == CandidateChunkManifestSource::FileIndirection)
    {
        return Ok(None);
    }
    if !is_vendor_prepared_chunk_family(resolved) {
        return Ok(None);
    }

    let manifest = copy_state
        .candidate_manifest
        .as_ref()
        .expect("candidate window implies a candidate manifest");
    let plan = if let Some(plan) = &copy_state.alternate_stream_plan {
        plan.clone()
    } else {
        let Some(plan) = build_alternate_stream_plan(copy_state.bucket_data_dir, manifest, candidate_window)? else {
            return Ok(None);
        };
        copy_state.alternate_stream_plan = Some(plan.clone());
        plan
    };

    let logical_offset = candidate_logical_prefix_len(manifest, candidate_window.record_index);
    let bucket_offset = plan
        .stream_base_offset
        .checked_add(logical_offset)
        .wrap_err("alternate logical stream offset overflowed")?;
    let bytes = read_bucket_chunk_bytes(
        copy_state.bucket_data_dir,
        plan.bucket_segment_id,
        plan.bucket_id,
        u32::try_from(bucket_offset).wrap_err("alternate logical stream offset exceeds u32")?,
        candidate_window.current.logical_size,
    )?;
    if Md5::digest(&bytes).as_slice() != candidate_window.current.md5 {
        bail!(
            "alternate logical stream checksum mismatch in bucket {}/{} at 0x{:X}",
            plan.bucket_segment_id,
            plan.bucket_id,
            bucket_offset,
        );
    }

    Ok(Some(bytes))
}

fn is_vendor_prepared_chunk_family(resolved: &ResolvedChunkRef) -> bool {
    resolved.flags != 0
        && resolved
            .compression_type
            .is_none_or(|compression_type| compression_type == 0)
}

fn build_alternate_stream_plan(
    bucket_data_dir: &Path,
    manifest: &CandidateChunkManifest,
    candidate_window: &CandidateChunkWindow,
) -> Result<Option<AlternateLogicalStreamPlan>> {
    for index_path in collect_pool_index_files(bucket_data_dir)? {
        let index_bytes = fs::read(&index_path)
            .wrap_err_with(|| format!("Failed to read {}", index_path.display()))?;
        if let Some(offset) = find_matching_alternate_record_offsets(&index_bytes, candidate_window)
            .into_iter()
            .next()
        {
            let record = parse_pool_index_record(&index_bytes[offset..offset + 32])?;
            let (bucket_segment_id, bucket_id) =
                parse_pool_index_file_identity(bucket_data_dir, &index_path)?;
            let stream_base_offset = u64::from(record.bucket_offset)
                .checked_sub(candidate_logical_prefix_len(manifest, candidate_window.record_index))
                .wrap_err("alternate logical stream base offset underflowed")?;
            return Ok(Some(AlternateLogicalStreamPlan {
                bucket_segment_id,
                bucket_id,
                stream_base_offset,
            }));
        }
    }
    Ok(None)
}

fn candidate_logical_prefix_len(manifest: &CandidateChunkManifest, record_index: usize) -> u64 {
    manifest
        .records
        .iter()
        .take(record_index)
        .map(|record| u64::from(record.logical_size))
        .sum()
}

fn collect_pool_index_files(pool_root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![pool_root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)
            .wrap_err_with(|| format!("Failed to enumerate {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(path);
            } else if path.extension() == Some(OsStr::new("index")) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn find_matching_alternate_record_offsets(
    index_bytes: &[u8],
    candidate_window: &CandidateChunkWindow,
) -> Vec<usize> {
    const INDEX_RECORD_LEN: usize = 32;
    if index_bytes.len() < INDEX_RECORD_LEN {
        return Vec::new();
    }

    let mut offsets = Vec::new();
    for offset in (0..=index_bytes.len() - INDEX_RECORD_LEN).step_by(INDEX_RECORD_LEN) {
        let Ok(record) = parse_pool_index_record(&index_bytes[offset..offset + INDEX_RECORD_LEN]) else {
            continue;
        };
        if record.chunk_size != candidate_window.current.logical_size
            || record.original_size != candidate_window.current.logical_size
            || record.checksum != candidate_window.current.md5
        {
            continue;
        }

        if let Some(next) = &candidate_window.next {
            let next_offset = offset + INDEX_RECORD_LEN;
            if next_offset + INDEX_RECORD_LEN > index_bytes.len() {
                continue;
            }
            let Ok(next_record) = parse_pool_index_record(&index_bytes[next_offset..next_offset + INDEX_RECORD_LEN]) else {
                continue;
            };
            if next_record.chunk_size != next.logical_size
                || next_record.original_size != next.logical_size
                || next_record.checksum != next.md5
            {
                continue;
            }
        }

        offsets.push(offset);
    }
    offsets
}

fn parse_pool_index_file_identity(pool_root: &Path, index_path: &Path) -> Result<(u32, u32)> {
    let relative = index_path.strip_prefix(pool_root).wrap_err_with(|| {
        format!("{} is not under {}", index_path.display(), pool_root.display())
    })?;
    let mut components = relative.components();
    let segment = components
        .next()
        .wrap_err_with(|| format!("{} is missing a segment directory", index_path.display()))?;
    let file_name = components
        .next()
        .wrap_err_with(|| format!("{} is missing an index file name", index_path.display()))?;
    let bucket_segment_id = segment
        .as_os_str()
        .to_string_lossy()
        .parse::<u32>()
        .wrap_err_with(|| format!("Invalid bucket segment path {}", index_path.display()))?;
    let bucket_id = Path::new(file_name.as_os_str())
        .file_stem()
        .wrap_err_with(|| format!("{} is missing a file stem", index_path.display()))?
        .to_string_lossy()
        .parse::<u32>()
        .wrap_err_with(|| format!("Invalid bucket index file {}", index_path.display()))?;
    Ok((bucket_segment_id, bucket_id))
}

fn parse_pool_index_record(bytes: &[u8]) -> Result<BucketIndexEntry> {
    if bytes.len() != 32 {
        bail!("pool index record must be exactly 32 bytes");
    }
    let mut checksum = [0_u8; 16];
    checksum.copy_from_slice(&bytes[12..28]);
    Ok(BucketIndexEntry {
        chunk_size: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        bucket_offset: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        original_size: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        checksum,
        trailer: Some(u32::from_be_bytes([bytes[28], bytes[29], bytes[30], bytes[31]])),
    })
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

    let seed_hex = hint
        .aux_md5_seed
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        " candidate_logical_size={} candidate_prepared_size={} candidate_crc32=0x{:08x} candidate_aux_md5_seed={seed_hex}",
        hint.logical_size,
        hint.prepared_size,
        hint.crc32,
    )
}

fn vendor_prepared_chunk_hint_for_resolved(
    resolved: &ResolvedChunkRef,
    candidate_window: Option<&CandidateChunkWindow>,
) -> Option<VendorPreparedChunkHint> {
    if resolved.flags != 0x2A {
        return None;
    }

    if resolved.compression_type.is_some_and(|compression_type| compression_type != 0) {
        return None;
    }

    candidate_window.and_then(CandidateChunkWindow::vendor_prepared_chunk_hint)
}

fn chunk_requires_transform(resolved: &ResolvedChunkRef) -> bool {
    if let Some(compression_type) = resolved.compression_type {
        return compression_type != 0;
    }

    !(resolved.flags == 0
        && resolved.index_entry.chunk_size == resolved.index_entry.original_size)
}

fn try_lz4_transform(
    raw_chunk_bytes: &[u8],
    original_size: u32,
    candidate_window: Option<&CandidateChunkWindow>,
    ext_dict: &[u8],
) -> Result<Vec<u8>> {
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
                && let Ok(bytes) = decompress_with_dict(
                    candidate,
                    usize::try_from(expected_size)?,
                    ext_dict,
                )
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
        _ => false,
    }
}

fn copy_continuation_blocks<W: Write>(
    file_chunk_index_dir: &Path,
    copy_state: &mut CopyState<'_, W>,
    mut remaining: u64,
    continuation: FileChunkContinuation,
) -> Result<u64> {
    let mut current_continuation = Some(continuation);
    while remaining != 0 {
        let Some(continuation) = current_continuation.take() else {
            break;
        };

        let continuation_offset = continuation.table_offset + continuation.table_prefix_bytes;
        if has_shard_at_offset(file_chunk_index_dir, continuation_offset) {
            remaining = copy_file_chunk_continuation_block(
                file_chunk_index_dir,
                copy_state,
                remaining,
                continuation_offset,
                &mut current_continuation,
            )?;
            continue;
        }

        if has_shard_at_offset(copy_state.chunk_index_dir, continuation_offset) {
            remaining =
                copy_chunk_index_descriptor_run(copy_state, remaining, continuation_offset)?;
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
    let continuation_encoding =
        detect_continuation_entry_encoding(file_chunk_index_dir, continuation_offset)?;
    let mut entry_offset = continuation_offset;

    loop {
        let entry = read_continuation_chunk_ref_entry(
            file_chunk_index_dir,
            entry_offset,
            continuation_encoding,
        )?;
        let resolved = resolve_aux_chunk_ref(
            copy_state.chunk_index_dir,
            copy_state.bucket_data_dir,
            entry.chunk_ref,
        )?;
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(copy_state, remaining, entry.chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
        if remaining == 0 {
            break;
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
    while remaining != 0 {
        let resolved = resolve_chunk_ref(
            copy_state.chunk_index_dir,
            copy_state.bucket_data_dir,
            chunk_ref,
        )?;
        remaining = match resolved {
            ChunkRefResolution::Data(resolved) => {
                write_resolved_chunk(copy_state, remaining, chunk_ref, &resolved)?
            }
            ChunkRefResolution::Skip => remaining,
        };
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
    use super::CopyState;
    use super::looks_like_image_header;
    use super::CandidateChunkWindow;
    use super::VendorPreparedChunkHint;
    use super::transform_chunk_bytes;
    use super::write_resolved_chunk;
    use crate::hyper::BucketIndexEntry;
    use crate::hyper::VirtualPath;
    use crate::hyper::index::ResolvedChunkRef;
    use crate::hyper::sqlite::CandidateChunkManifest;
    use crate::hyper::sqlite::CandidateChunkManifestSource;
    use crate::hyper::sqlite::CandidateChunkRecord;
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
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: 8,
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
        assert!(output.is_empty());
    }

    #[test]
    fn flagged_0x2a_failure_includes_adjacent_manifest_aux_seed() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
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
                0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40,
                0x7A, 0xA1, 0x75, 0xED,
            ],
            flags: 1,
            logical_size: 0x1CFA,
            chunk_ref: 25,
            next_logical_size: 0x1CE7,
            crc32: 0x371D_B562,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
        assert!(
            error
                .to_string()
                .contains("candidate_crc32=0xe5e64e4a")
        );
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
        assert!(output.is_empty());
    }

    #[test]
    fn flagged_chunks_can_lz4_transform_into_image_bytes() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let raw_chunk = compressed[4..].to_vec();
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let raw_chunk = compress(&jpegish);
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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

        let source = VirtualPath::default()
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let mut raw_chunk = vec![0x6A, 0x00, 0x14];
        raw_chunk.extend_from_slice(&compressed[4..]);
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
            alternate_stream_plan: None,
            lz4_dict: dict.clone(),
            output: &mut output,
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
                0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40,
                0x7A, 0xA1, 0x75, 0xED,
            ],
            flags: 1,
            logical_size: 0x1CFA,
            chunk_ref: 0xA5_28_C0_1B,
            next_logical_size: 0x1CE7,
            crc32: 0x371D_B562,
        };
        let mut output = Vec::new();
        let mut copy_state = CopyState {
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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

        let bucket_segment_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&bucket_segment_dir).expect("bucket segment dir should create");

        let expected = b"hello from file indirection";
        let candidate_raw = compress(expected);
        std::fs::write(bucket_segment_dir.join("24.bucket"), &candidate_raw)
            .expect("candidate bucket file should be written");
        std::fs::write(bucket_segment_dir.join("99.bucket"), [0xAA, 0xBB, 0xCC, 0xDD])
            .expect("primary bucket file should be written");

        let mut bucket24_index = vec![0_u8; 28];
        bucket24_index[0..4].copy_from_slice(&(u32::try_from(candidate_raw.len()).expect("len fits u32")).to_be_bytes());
        bucket24_index[4..8].copy_from_slice(&0_u32.to_be_bytes());
        bucket24_index[8..12].copy_from_slice(&(u32::try_from(expected.len()).expect("len fits u32")).to_be_bytes());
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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

        let remaining = write_resolved_chunk(&mut copy_state, u64::try_from(expected.len()).expect("len fits u64"), 0xDEAD_BEEF, &resolved)
            .expect("file-indirected manifest should read from its own candidate chunk refs");

        assert_eq!(remaining, 0);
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
                    0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A, 0x40,
                    0x7A, 0xA1, 0x75, 0xED,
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
                    0x66, 0x7B, 0x9E, 0xFF, 0x8F, 0x9B, 0x30, 0x0A, 0x64, 0xB9, 0x0A,
                    0x40, 0x7A, 0xA1, 0x75, 0xED,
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
    fn flagged_0x1d_chunks_can_read_from_alternate_logical_stream() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket dir should create");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk index dir should create");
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
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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

        let source = VirtualPath::default()
            .resolve("/docs/example.bin")
            .expect("path should resolve");
        let raw_chunk = vec![1_u8, 2, 3, 4, 5, 6, 7, 8];
        let mut output = Vec::new();
        let mut copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(raw_chunk.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
            alternate_stream_plan: None,
            lz4_dict: Vec::new(),
            output: &mut output,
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
}
