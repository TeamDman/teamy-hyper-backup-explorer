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
use crate::hyper::index::resolve_chunk_ref;
use crate::hyper::sqlite::CandidateChunkManifest;
use crate::hyper::sqlite::CandidateChunkRecord;
use crate::hyper::sqlite::load_candidate_chunk_manifest;
use crate::hyper::vfs::EntryKind;
use crate::hyper::vfs::VirtualPath;
use eyre::Context;
use eyre::Result;
use eyre::bail;
use lz4_flex::block::decompress;
use lz4_flex::block::decompress_size_prepended;
use lz4_flex::block::decompress_with_dict;
use md5::Digest;
use md5::Md5;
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
    lz4_dict: Vec<u8>,
    output: &'a mut W,
}

impl<W: Write> CopyState<'_, W> {
    fn next_candidate_record(&mut self, chunk_ref: u64) -> Option<CandidateChunkRecord> {
        let record = self
            .candidate_manifest
            .as_ref()?
            .records
            .get(self.next_candidate_record_index)?
            .clone();
        self.next_candidate_record_index += 1;
        (record.chunk_ref == chunk_ref).then_some(record)
    }
}

fn write_resolved_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    chunk_ref: u64,
    resolved: &ResolvedChunkRef,
) -> Result<u64> {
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

    let candidate_record = copy_state.next_candidate_record(chunk_ref);
    let chunk_bytes = transform_chunk_bytes(
        copy_state,
        remaining,
        resolved,
        &raw_chunk_bytes,
        candidate_record.as_ref(),
    )?;

    let write_len = usize::try_from(remaining.min(u64::try_from(chunk_bytes.len())?))?;
    copy_state
        .output
        .write_all(&chunk_bytes[..write_len])
        .wrap_err_with(|| format!("Failed to write {}", copy_state.target_label))?;
    copy_state.push_lz4_dict_bytes(&chunk_bytes[..write_len]);
    Ok(remaining - u64::try_from(write_len)?)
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
    copy_state: &CopyState<'_, W>,
    remaining: u64,
    resolved: &ResolvedChunkRef,
    raw_chunk_bytes: &[u8],
    candidate_record: Option<&CandidateChunkRecord>,
) -> Result<Vec<u8>> {
    if !chunk_requires_transform(resolved) {
        return Ok(raw_chunk_bytes.to_vec());
    }

    let transform_context = format_chunk_transform_context(resolved);

    let transformed = try_lz4_transform(
        raw_chunk_bytes,
        resolved.index_entry.original_size,
        candidate_record,
        &copy_state.lz4_dict,
    )
        .wrap_err_with(|| {
            format!(
                "Unsupported transformed chunk in {}: chunk_size={} original_size={} {}; decrypt/decompress support for flagged chunks is not implemented yet",
                copy_state.source.render(),
                resolved.index_entry.chunk_size,
                resolved.index_entry.original_size,
                transform_context,
            )
        })?;

    if candidate_record.is_none() && !is_known_image_path(copy_state.source) {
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
    candidate_record: Option<&CandidateChunkRecord>,
    ext_dict: &[u8],
) -> Result<Vec<u8>> {
    let mut expected_sizes = Vec::with_capacity(2);
    if let Some(record) = candidate_record {
        expected_sizes.push(record.logical_size);
    }
    if !expected_sizes.contains(&original_size) {
        expected_sizes.push(original_size);
    }

    for expected_size in expected_sizes {
        for skip in 0..=32.min(raw_chunk_bytes.len()) {
            let candidate = &raw_chunk_bytes[skip..];
            if let Ok(bytes) = decompress(candidate, usize::try_from(expected_size)?)
                && candidate_bytes_match(candidate_record, &bytes)?
            {
                return Ok(bytes);
            }

            let mut size_prefixed = Vec::with_capacity(4 + candidate.len());
            size_prefixed.extend_from_slice(&expected_size.to_le_bytes());
            size_prefixed.extend_from_slice(candidate);
            if let Ok(bytes) = decompress_size_prepended(&size_prefixed)
                && candidate_bytes_match(candidate_record, &bytes)?
            {
                return Ok(bytes);
            }

            if !ext_dict.is_empty()
                && let Ok(bytes) = decompress_with_dict(
                    candidate,
                    usize::try_from(expected_size)?,
                    ext_dict,
                )
                && candidate_bytes_match(candidate_record, &bytes)?
            {
                return Ok(bytes);
            }
        }
    }

    bail!("no supported LZ4 framing matched the raw chunk bytes")
}

fn candidate_bytes_match(
    candidate_record: Option<&CandidateChunkRecord>,
    bytes: &[u8],
) -> Result<bool> {
    let Some(record) = candidate_record else {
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
    use super::transform_chunk_bytes;
    use super::write_resolved_chunk;
    use crate::hyper::BucketIndexEntry;
    use crate::hyper::VirtualPath;
    use crate::hyper::index::ResolvedChunkRef;
    use crate::hyper::sqlite::CandidateChunkManifest;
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
        assert!(
            error
                .to_string()
                .contains("missing candidate metadata for non-image transformed chunk")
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
            .resolve("/photo/example.jpg")
            .expect("path should resolve");
        let jpegish = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let compressed = compress_prepend_size(&jpegish);
        let raw_chunk = compressed[4..].to_vec();
        let mut output = Vec::new();
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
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
            &copy_state,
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
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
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
            &copy_state,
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
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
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
            &copy_state,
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
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(jpegish.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                records: vec![candidate_record.clone()],
            }),
            next_candidate_record_index: 0,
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
            &copy_state,
            u64::try_from(jpegish.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            Some(&candidate_record),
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
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(expected.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: Some(CandidateChunkManifest {
                cand_id: 1,
                records: vec![candidate_record.clone()],
            }),
            next_candidate_record_index: 0,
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
            &copy_state,
            u64::try_from(expected.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            Some(&candidate_record),
        )
        .expect("dependent lz4 block should decode with external dictionary");
        assert_eq!(transformed, expected);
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
        let copy_state = CopyState {
            chunk_index_dir: &chunk_index_dir,
            bucket_data_dir: &bucket_data_dir,
            source: &source,
            initial_size: u64::try_from(raw_chunk.len()).expect("len fits u64"),
            target_label: "memory buffer",
            candidate_manifest: None,
            next_candidate_record_index: 0,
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
            &copy_state,
            u64::try_from(raw_chunk.len()).expect("len fits u64"),
            &resolved,
            &raw_chunk,
            None,
        )
        .expect("explicit cType=0 should bypass transform heuristics");

        assert_eq!(transformed, raw_chunk);
    }
}
