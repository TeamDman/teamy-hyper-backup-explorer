use crate::hyper::archive::BackupArchive;
use crate::hyper::index::ResolvedChunkRef;
use crate::hyper::index::read_bucket_chunk_bytes;
use crate::hyper::index::read_file_chunk_record;
use crate::hyper::index::read_sharded_u64;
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

    if entry.size == 0 {
        return Ok(final_destination);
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
    let chunk_index_refs = file_chunk_record.chunk_index_refs;
    let continuation = file_chunk_record.continuation;

    let chunk_index_dir = archive.chunk_index_dir();
    let bucket_data_dir = archive.bucket_data_dir();
    let mut remaining = entry.size;

    for chunk_ref in chunk_index_refs {
        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, chunk_ref)?;
        remaining = write_resolved_chunk(
            &bucket_data_dir,
            source,
            &final_destination,
            &mut output,
            remaining,
            &resolved,
        )?;
        if remaining == 0 {
            break;
        }
    }

    if remaining != 0
        && let Some(continuation) = continuation
    {
        let mut continuation_offset = continuation.table_offset + continuation.table_prefix_bytes;
        while remaining != 0 {
            let aux_ref = read_sharded_u64(file_chunk_index_dir, continuation_offset)?;
            let resolved = resolve_aux_chunk_ref(&chunk_index_dir, &bucket_data_dir, aux_ref)?;
            remaining = write_resolved_chunk(
                &bucket_data_dir,
                source,
                &final_destination,
                &mut output,
                remaining,
                &resolved,
            )?;
            continuation_offset += 8;
        }
    }

    if remaining != 0 {
        bail!(
            "Copy for {} ended with {} bytes remaining",
            source.render(),
            remaining,
        );
    }

    Ok(final_destination)
}

fn write_resolved_chunk(
    bucket_data_dir: &Path,
    source: &VirtualPath,
    final_destination: &Path,
    output: &mut std::fs::File,
    remaining: u64,
    resolved: &ResolvedChunkRef,
) -> Result<u64> {
    if resolved.index_entry.chunk_size != resolved.index_entry.original_size {
        bail!(
            "Unsupported transformed chunk in {}: chunk_size={} original_size={} flags=0x{:02X}",
            source.render(),
            resolved.index_entry.chunk_size,
            resolved.index_entry.original_size,
            resolved.flags,
        );
    }

    let chunk_bytes = read_bucket_chunk_bytes(
        bucket_data_dir,
        resolved.bucket_id,
        resolved.index_entry.bucket_offset,
        resolved.index_entry.chunk_size,
    )?;
    let checksum = Md5::digest(&chunk_bytes);
    if checksum.as_slice() != resolved.index_entry.checksum {
        bail!(
            "Chunk checksum mismatch while copying {} from bucket {}",
            source.render(),
            resolved.bucket_id,
        );
    }

    let write_len = usize::try_from(remaining.min(u64::from(resolved.index_entry.original_size)))?;
    output
        .write_all(&chunk_bytes[..write_len])
        .wrap_err_with(|| format!("Failed to write {}", final_destination.display()))?;
    Ok(remaining - u64::try_from(write_len)?)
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
