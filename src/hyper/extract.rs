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
use crate::hyper::vfs::EntryKind;
use crate::hyper::vfs::VirtualPath;
use eyre::Context;
use eyre::Result;
use eyre::bail;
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
    let chunk_index_dir = archive.chunk_index_dir();
    let bucket_data_dir = archive.bucket_data_dir();
    let mut remaining = entry.size;
    let mut copy_state = CopyState {
        chunk_index_dir: &chunk_index_dir,
        bucket_data_dir: &bucket_data_dir,
        source,
        target_label,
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
                write_resolved_chunk(&mut copy_state, remaining, &resolved)?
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
    target_label: &'a str,
    output: &'a mut W,
}

fn write_resolved_chunk<W: Write>(
    copy_state: &mut CopyState<'_, W>,
    remaining: u64,
    resolved: &ResolvedChunkRef,
) -> Result<u64> {
    if resolved.index_entry.chunk_size != resolved.index_entry.original_size {
        bail!(
            "Unsupported transformed chunk in {}: chunk_size={} original_size={} flags=0x{:02X}",
            copy_state.source.render(),
            resolved.index_entry.chunk_size,
            resolved.index_entry.original_size,
            resolved.flags,
        );
    }

    let chunk_bytes = read_bucket_chunk_bytes(
        copy_state.bucket_data_dir,
        resolved.bucket_segment_id,
        resolved.bucket_id,
        resolved.index_entry.bucket_offset,
        resolved.index_entry.chunk_size,
    )?;
    let checksum = Md5::digest(&chunk_bytes);
    if checksum.as_slice() != resolved.index_entry.checksum {
        bail!(
            "Chunk checksum mismatch while copying {} from bucket {}/{}",
            copy_state.source.render(),
            resolved.bucket_segment_id,
            resolved.bucket_id,
        );
    }

    let write_len = usize::try_from(remaining.min(u64::from(resolved.index_entry.original_size)))?;
    copy_state
        .output
        .write_all(&chunk_bytes[..write_len])
        .wrap_err_with(|| format!("Failed to write {}", copy_state.target_label))?;
    Ok(remaining - u64::try_from(write_len)?)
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
                write_resolved_chunk(copy_state, remaining, &resolved)?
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
                write_resolved_chunk(copy_state, remaining, &resolved)?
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
