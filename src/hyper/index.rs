use eyre::Context;
use eyre::Result;
use eyre::bail;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

const SHARD_SIZE_BYTES: u64 = 8 * 1024 * 1024;
const VIRTUAL_FILE_RECORD_LEN: usize = 56;
const FILE_CHUNK_HEADER_LEN: usize = 12;
const CHUNK_INDEX_DESCRIPTOR_LEN: usize = 29;
const POOL_INDEX_ENTRY_LEN: usize = 28;
const REGULAR_FILE_CHUNK_KIND: u32 = 0x89;
const FILE_CHUNK_CONTINUATION_PREFIX: u32 = 0x7400_0000;
const FILE_CHUNK_CONTINUATION_OFFSET_MASK: u32 = 0x7FFF_FFFF;
const FILE_CHUNK_CONTINUATION_PREFIX_BYTES: u64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualFileRecord {
    pub file_chunk_index_id: u16,
    pub file_chunk_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkRecord {
    pub kind: u32,
    pub chunk_index_refs: Vec<u64>,
    pub continuation: Option<FileChunkContinuation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkContinuation {
    pub table_offset: u64,
    pub table_prefix_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationEntryEncoding {
    BigEndianU64,
    BigEndianU48WithTrailingPadding,
    BigEndianU32WithTrailingOne,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationChunkRefRead {
    pub chunk_ref: u64,
    pub next_entry_offset: u64,
    pub next_continuation: Option<FileChunkContinuation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkIndexDescriptor {
    pub bucket_id: u32,
    pub flags: u8,
    pub bucket_index_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketIndexEntry {
    pub chunk_size: u32,
    pub bucket_offset: u32,
    pub original_size: u32,
    pub checksum: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChunkRef {
    pub bucket_id: u32,
    pub flags: u8,
    pub index_entry: BucketIndexEntry,
}

/// # Errors
///
/// This function will return an error if the virtual-file shard cannot be read
/// or if the record cannot be decoded.
pub fn read_virtual_file_record(
    index_dir: &Path,
    off_virtual_file: u64,
) -> Result<VirtualFileRecord> {
    let bytes = read_sharded_bytes(index_dir, off_virtual_file, VIRTUAL_FILE_RECORD_LEN)?;
    Ok(VirtualFileRecord {
        file_chunk_index_id: u16::from_be_bytes([bytes[48], bytes[49]]),
        file_chunk_offset: u32::from_be_bytes([bytes[52], bytes[53], bytes[54], bytes[55]]),
    })
}

/// # Errors
///
/// This function will return an error if the file-chunk shard cannot be read,
/// if the record kind is unsupported, or if the chunk-reference list is malformed.
pub fn read_file_chunk_record(index_dir: &Path, file_chunk_offset: u64) -> Result<FileChunkRecord> {
    let header = read_sharded_bytes(index_dir, file_chunk_offset, FILE_CHUNK_HEADER_LEN)?;
    let kind = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if kind != REGULAR_FILE_CHUNK_KIND {
        bail!("Unsupported file chunk record kind 0x{kind:08X}");
    }

    let chunk_ref_bytes = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if chunk_ref_bytes % 8 != 0 {
        bail!(
            "Malformed file chunk record at offset {file_chunk_offset}: ref byte count {chunk_ref_bytes} is not divisible by 8"
        );
    }

    if chunk_ref_bytes < 8 {
        bail!(
            "Malformed file chunk record at offset {file_chunk_offset}: ref byte count {chunk_ref_bytes} is too small"
        );
    }

    let ref_count = usize::try_from(chunk_ref_bytes / 8).wrap_err_with(|| {
        format!("Too many chunk refs at file chunk offset {file_chunk_offset}")
    })?;
    let ref_bytes = read_sharded_bytes(
        index_dir,
        file_chunk_offset + FILE_CHUNK_HEADER_LEN as u64,
        ref_count * 8,
    )?;

    let mut chunk_index_refs = ref_bytes
        .chunks_exact(8)
        .map(|chunk| {
            u64::from_be_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ])
        })
        .collect::<Vec<_>>();

    let continuation = chunk_index_refs
        .last()
        .copied()
        .and_then(parse_file_chunk_continuation);
    if continuation.is_some() {
        chunk_index_refs.pop();
    }

    Ok(FileChunkRecord {
        kind,
        chunk_index_refs,
        continuation,
    })
}

/// # Errors
///
/// This function will return an error if the sharded chunk-index descriptor
/// cannot be read or decoded.
pub fn read_chunk_index_descriptor(
    chunk_index_dir: &Path,
    chunk_index_global_offset: u64,
) -> Result<ChunkIndexDescriptor> {
    let bytes = read_sharded_bytes(
        chunk_index_dir,
        chunk_index_global_offset,
        CHUNK_INDEX_DESCRIPTOR_LEN,
    )?;
    Ok(ChunkIndexDescriptor {
        bucket_id: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        flags: bytes[4],
        bucket_index_offset: u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]),
    })
}

/// # Errors
///
/// This function will return an error if the bucket index file cannot be read
/// or if the 28-byte entry cannot be decoded.
pub fn read_bucket_index_entry(
    bucket_data_dir: &Path,
    bucket_id: u32,
    bucket_index_offset: u32,
) -> Result<BucketIndexEntry> {
    let index_path = bucket_data_dir.join(format!("{bucket_id}.index"));
    let bytes = read_file_bytes_at(
        &index_path,
        u64::from(bucket_index_offset),
        POOL_INDEX_ENTRY_LEN,
    )?;
    let mut checksum = [0_u8; 16];
    checksum.copy_from_slice(&bytes[12..28]);

    Ok(BucketIndexEntry {
        chunk_size: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        bucket_offset: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        original_size: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        checksum,
    })
}

/// # Errors
///
/// This function will return an error if the bucket file cannot be read.
pub fn read_bucket_chunk_bytes(
    bucket_data_dir: &Path,
    bucket_id: u32,
    bucket_offset: u32,
    chunk_size: u32,
) -> Result<Vec<u8>> {
    let bucket_path = bucket_data_dir.join(format!("{bucket_id}.bucket"));
    read_file_bytes_at(
        &bucket_path,
        u64::from(bucket_offset),
        usize::try_from(chunk_size)?,
    )
}

/// # Errors
///
/// This function will return an error if the standard chunk-index descriptor or
/// bucket entry cannot be read.
pub fn resolve_chunk_ref(
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
) -> Result<ResolvedChunkRef> {
    let raw = read_chunk_index_descriptor_bytes(chunk_index_dir, chunk_ref)?;

    if let Some(resolved) = parse_standard_descriptor(&raw)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_aux_direct_descriptor(&raw)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_direct_descriptor_run_layout(&raw)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_prefixed_direct_descriptor_run_layout(&raw)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(second_level_ref) = parse_aux_indirect_descriptor_ref(&raw)
        && let Ok(second_level) =
            read_chunk_index_descriptor_bytes(chunk_index_dir, second_level_ref)
    {
        if let Some(resolved) = parse_aux_second_level_layout_c(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = parse_aux_second_level_layout_d(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = parse_aux_second_level_layout_e(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = scan_bucket_entry_candidates(bucket_data_dir, &second_level) {
            return Ok(resolved);
        }
    }

    bail!("Unsupported chunk descriptor at offset {chunk_ref}")
}

/// # Errors
///
/// This function will return an error if the observed continuation layouts
/// cannot be resolved into a concrete bucket entry.
pub fn resolve_aux_chunk_ref(
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
) -> Result<ResolvedChunkRef> {
    let first_level = read_chunk_index_descriptor_bytes(chunk_index_dir, chunk_ref)?;

    if let Some(resolved) = parse_aux_direct_descriptor(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_prefixed_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_aux_second_level_layout_c(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_aux_second_level_layout_d(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(resolved) = parse_aux_second_level_layout_e(&first_level)
        .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
    {
        return Ok(resolved);
    }

    if let Some(second_level_ref) = parse_aux_indirect_descriptor_ref(&first_level)
        && let Ok(second_level) =
            read_chunk_index_descriptor_bytes(chunk_index_dir, second_level_ref)
    {
        if let Some(resolved) = parse_aux_second_level_layout_c(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = parse_aux_second_level_layout_d(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = parse_aux_second_level_layout_e(&second_level)
            .and_then(|candidate| resolve_bucket_entry(bucket_data_dir, candidate))
        {
            return Ok(resolved);
        }

        if let Some(resolved) = scan_bucket_entry_candidates(bucket_data_dir, &second_level) {
            return Ok(resolved);
        }
    }

    bail!("Unsupported auxiliary chunk descriptor at offset {chunk_ref}")
}

/// # Errors
///
/// This function will return an error if the sharded index entry cannot be read.
pub fn read_continuation_chunk_ref(
    index_dir: &Path,
    global_offset: u64,
    encoding: ContinuationEntryEncoding,
) -> Result<u64> {
    let bytes = read_sharded_bytes(index_dir, global_offset, 8)?;
    match encoding {
        ContinuationEntryEncoding::BigEndianU64 => Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        ContinuationEntryEncoding::BigEndianU48WithTrailingPadding => {
            if bytes[6] != 0 || bytes[7] != 0 {
                bail!(
                    "Malformed padded continuation entry at offset {global_offset}: trailing bytes are {:02X} {:02X}",
                    bytes[6],
                    bytes[7],
                );
            }

            Ok(u64::from_be_bytes([
                0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
            ]))
        }
        ContinuationEntryEncoding::BigEndianU32WithTrailingOne => {
            if bytes[4] != 0 || bytes[5] != 0 || bytes[6] != 0 || bytes[7] != 1 {
                bail!(
                    "Malformed tagged continuation entry at offset {global_offset}: trailing bytes are {:02X} {:02X} {:02X} {:02X}",
                    bytes[4],
                    bytes[5],
                    bytes[6],
                    bytes[7],
                );
            }

            Ok(u64::from(u32::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
    }
}

/// # Errors
///
/// This function will return an error if the continuation entry cannot be read
/// or if a chained continuation marker is malformed.
pub fn read_continuation_chunk_ref_entry(
    index_dir: &Path,
    global_offset: u64,
    encoding: ContinuationEntryEncoding,
) -> Result<ContinuationChunkRefRead> {
    match encoding {
        ContinuationEntryEncoding::BigEndianU64 => {
            let chunk_ref = read_continuation_chunk_ref(index_dir, global_offset, encoding)?;
            let marker_bytes = read_sharded_bytes(index_dir, global_offset + 8, 8)?;
            let next_continuation = parse_file_chunk_continuation(u64::from_be_bytes([
                marker_bytes[0],
                marker_bytes[1],
                marker_bytes[2],
                marker_bytes[3],
                marker_bytes[4],
                marker_bytes[5],
                marker_bytes[6],
                marker_bytes[7],
            ]));

            Ok(ContinuationChunkRefRead {
                chunk_ref,
                next_entry_offset: global_offset + 8,
                next_continuation,
            })
        }
        ContinuationEntryEncoding::BigEndianU48WithTrailingPadding => {
            let bytes = read_sharded_bytes(index_dir, global_offset, 8)?;
            let chunk_ref = u64::from_be_bytes([
                0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
            ]);

            if bytes[6] == 0 && bytes[7] == 0 {
                return Ok(ContinuationChunkRefRead {
                    chunk_ref,
                    next_entry_offset: global_offset + 8,
                    next_continuation: None,
                });
            }

            let marker_bytes = read_sharded_bytes(index_dir, global_offset + 6, 8)?;
            let marker = u64::from_be_bytes([
                marker_bytes[0],
                marker_bytes[1],
                marker_bytes[2],
                marker_bytes[3],
                marker_bytes[4],
                marker_bytes[5],
                marker_bytes[6],
                marker_bytes[7],
            ]);
            let Some(next_continuation) = parse_file_chunk_continuation(marker) else {
                bail!(
                    "Malformed padded continuation entry at offset {global_offset}: trailing bytes are {:02X} {:02X}",
                    bytes[6],
                    bytes[7],
                );
            };

            Ok(ContinuationChunkRefRead {
                chunk_ref,
                next_entry_offset: global_offset + 6,
                next_continuation: Some(next_continuation),
            })
        }
        ContinuationEntryEncoding::BigEndianU32WithTrailingOne => {
            let bytes = read_sharded_bytes(index_dir, global_offset, 8)?;
            let chunk_ref = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));

            if bytes[4] == 0 && bytes[5] == 0 && bytes[6] == 0 && bytes[7] == 1 {
                return Ok(ContinuationChunkRefRead {
                    chunk_ref,
                    next_entry_offset: global_offset + 8,
                    next_continuation: None,
                });
            }

            let marker_bytes = read_sharded_bytes(index_dir, global_offset + 4, 8)?;
            let marker = u64::from_be_bytes([
                marker_bytes[0],
                marker_bytes[1],
                marker_bytes[2],
                marker_bytes[3],
                marker_bytes[4],
                marker_bytes[5],
                marker_bytes[6],
                marker_bytes[7],
            ]);
            let Some(next_continuation) = parse_file_chunk_continuation(marker) else {
                bail!(
                    "Malformed tagged continuation entry at offset {global_offset}: trailing bytes are {:02X} {:02X} {:02X} {:02X}",
                    bytes[4],
                    bytes[5],
                    bytes[6],
                    bytes[7],
                );
            };

            Ok(ContinuationChunkRefRead {
                chunk_ref,
                next_entry_offset: global_offset + 4,
                next_continuation: Some(next_continuation),
            })
        }
    }
}

/// # Errors
///
/// This function will return an error if the continuation table cannot be read
/// or if its entry encoding is not one of the observed formats.
pub fn detect_continuation_entry_encoding(
    index_dir: &Path,
    table_offset: u64,
) -> Result<ContinuationEntryEncoding> {
    let bytes = read_sharded_bytes(index_dir, table_offset, 16)?;
    let first_u64 = u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let second_u64 = u64::from_be_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    if second_u64.checked_sub(first_u64) == Some(29) {
        return Ok(ContinuationEntryEncoding::BigEndianU64);
    }

    if bytes[6] == 0 && bytes[7] == 0 && bytes[14] == 0 && bytes[15] == 0 {
        let first_u48 = u64::from_be_bytes([
            0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
        ]);
        let second_u48 = u64::from_be_bytes([
            0, 0, bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        if second_u48.checked_sub(first_u48) == Some(29) {
            return Ok(ContinuationEntryEncoding::BigEndianU48WithTrailingPadding);
        }
    }

    if bytes[4] == 0
        && bytes[5] == 0
        && bytes[6] == 0
        && bytes[7] == 1
        && bytes[12] == 0
        && bytes[13] == 0
        && bytes[14] == 0
        && bytes[15] == 1
    {
        let first_u32 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let second_u32 = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if second_u32.checked_sub(first_u32) == Some(29) {
            return Ok(ContinuationEntryEncoding::BigEndianU32WithTrailingOne);
        }
    }

    bail!("Unsupported continuation table encoding at offset {table_offset}")
}

#[must_use]
pub fn has_shard_at_offset(index_dir: &Path, global_offset: u64) -> bool {
    let shard = global_offset / SHARD_SIZE_BYTES;
    index_dir.join(format!("{shard}.idx")).is_file()
}

fn parse_file_chunk_continuation(raw: u64) -> Option<FileChunkContinuation> {
    if (raw >> 32) != u64::from(FILE_CHUNK_CONTINUATION_PREFIX) {
        return None;
    }

    let payload = u32::try_from(raw & u64::from(u32::MAX)).ok()?;
    Some(FileChunkContinuation {
        table_offset: u64::from(payload & FILE_CHUNK_CONTINUATION_OFFSET_MASK),
        table_prefix_bytes: if (payload & !FILE_CHUNK_CONTINUATION_OFFSET_MASK) != 0 {
            FILE_CHUNK_CONTINUATION_PREFIX_BYTES
        } else {
            0
        },
    })
}

fn read_chunk_index_descriptor_bytes(chunk_index_dir: &Path, chunk_ref: u64) -> Result<Vec<u8>> {
    read_sharded_bytes(chunk_index_dir, chunk_ref, CHUNK_INDEX_DESCRIPTOR_LEN)
}

fn parse_aux_direct_descriptor(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < 9 {
        return None;
    }

    Some((
        u32::from(raw[4]),
        u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]),
        raw[0],
    ))
}

fn parse_direct_descriptor_run_layout(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < CHUNK_INDEX_DESCRIPTOR_LEN {
        return None;
    }

    Some((
        u32::from(raw[0]),
        u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]),
        raw[raw.len() - 1],
    ))
}

fn parse_prefixed_direct_descriptor_run_layout(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < CHUNK_INDEX_DESCRIPTOR_LEN {
        return None;
    }

    Some((
        u32::from(raw[3]),
        u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
        raw[2],
    ))
}

fn parse_standard_descriptor(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < 9 {
        return None;
    }

    Some((
        u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
        u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]),
        raw[4],
    ))
}

fn parse_aux_indirect_descriptor_ref(raw: &[u8]) -> Option<u64> {
    if raw.len() < 9 {
        return None;
    }

    let pointer =
        u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]) & FILE_CHUNK_CONTINUATION_OFFSET_MASK;
    if pointer == 0 {
        return None;
    }

    Some(u64::from(pointer))
}

fn parse_aux_second_level_layout_c(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < CHUNK_INDEX_DESCRIPTOR_LEN {
        return None;
    }

    Some((
        u32::from(*raw.last()?),
        u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
        raw[raw.len() - 2],
    ))
}

fn parse_aux_second_level_layout_d(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < 17 {
        return None;
    }

    Some((
        u32::from(raw[11]),
        u32::from_be_bytes([raw[13], raw[14], raw[15], raw[16]]),
        raw[12],
    ))
}

fn parse_aux_second_level_layout_e(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < 25 {
        return None;
    }

    Some((
        u32::from(raw[20]),
        u32::from_be_bytes([raw[21], raw[22], raw[23], raw[24]]),
        raw[11],
    ))
}

fn resolve_bucket_entry(
    bucket_data_dir: &Path,
    candidate: (u32, u32, u8),
) -> Option<ResolvedChunkRef> {
    let (bucket_id, bucket_index_offset, flags) = candidate;
    if bucket_id == 0 {
        return None;
    }

    match read_bucket_index_entry(bucket_data_dir, bucket_id, bucket_index_offset) {
        Ok(index_entry)
            if index_entry.chunk_size > 0
                && index_entry.original_size > 0
                && bucket_entry_fits(bucket_data_dir, bucket_id, &index_entry) =>
        {
            Some(ResolvedChunkRef {
                bucket_id,
                flags,
                index_entry,
            })
        }
        _ => None,
    }
}

fn scan_bucket_entry_candidates(bucket_data_dir: &Path, raw: &[u8]) -> Option<ResolvedChunkRef> {
    if raw.len() < 5 {
        return None;
    }

    for start in 0..=(raw.len() - 5) {
        let bucket_id = u32::from(raw[start]);
        let bucket_index_offset = u32::from_be_bytes([
            raw[start + 1],
            raw[start + 2],
            raw[start + 3],
            raw[start + 4],
        ]);
        let flags = start.checked_sub(1).map_or(0, |index| raw[index]);
        if let Some(resolved) =
            resolve_bucket_entry(bucket_data_dir, (bucket_id, bucket_index_offset, flags))
        {
            return Some(resolved);
        }
    }

    None
}

fn bucket_entry_fits(
    bucket_data_dir: &Path,
    bucket_id: u32,
    index_entry: &BucketIndexEntry,
) -> bool {
    let bucket_path = bucket_data_dir.join(format!("{bucket_id}.bucket"));
    let Ok(metadata) = std::fs::metadata(bucket_path) else {
        return false;
    };

    let chunk_end = u64::from(index_entry.bucket_offset) + u64::from(index_entry.chunk_size);
    chunk_end <= metadata.len()
}

fn read_sharded_bytes(index_dir: &Path, global_offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut remaining = len;
    let mut offset = global_offset;
    let mut output = Vec::with_capacity(len);

    while remaining > 0 {
        let shard = offset / SHARD_SIZE_BYTES;
        let local = offset % SHARD_SIZE_BYTES;
        let shard_path = index_dir.join(format!("{shard}.idx"));
        let bytes_in_shard = usize::try_from((SHARD_SIZE_BYTES - local).min(remaining as u64))?;
        let bytes = read_file_bytes_at(&shard_path, local, bytes_in_shard)?;
        output.extend_from_slice(&bytes);
        remaining -= bytes_in_shard;
        offset += u64::try_from(bytes_in_shard)?;
    }

    Ok(output)
}

fn read_file_bytes_at(path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut file =
        File::open(path).wrap_err_with(|| format!("Failed to open {}", path.display()))?;
    file.seek(SeekFrom::Start(offset))
        .wrap_err_with(|| format!("Failed to seek to {offset} in {}", path.display()))?;

    let mut bytes = vec![0_u8; len];
    file.read_exact(&mut bytes).wrap_err_with(|| {
        format!(
            "Failed to read {len} bytes from {} at offset {offset}",
            path.display()
        )
    })?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::ContinuationEntryEncoding;
    use super::FileChunkContinuation;
    use super::parse_aux_direct_descriptor;
    use super::parse_aux_indirect_descriptor_ref;
    use super::parse_aux_second_level_layout_c;
    use super::parse_aux_second_level_layout_d;
    use super::parse_aux_second_level_layout_e;
    use super::parse_direct_descriptor_run_layout;
    use super::parse_file_chunk_continuation;
    use super::parse_prefixed_direct_descriptor_run_layout;
    use super::read_continuation_chunk_ref;
    use super::read_continuation_chunk_ref_entry;
    use super::resolve_aux_chunk_ref;
    use md5::Digest;
    use md5::Md5;

    #[test]
    fn parses_file_chunk_continuation_without_prefix_skip() {
        let continuation = parse_file_chunk_continuation(0x7400_0000_000F_6654)
            .expect("continuation should parse");
        assert_eq!(continuation.table_offset, 0x000F_6654);
        assert_eq!(continuation.table_prefix_bytes, 0);
    }

    #[test]
    fn parses_file_chunk_continuation_with_prefix_skip() {
        let continuation = parse_file_chunk_continuation(0x7400_0000_9B88_FCE2)
            .expect("continuation should parse");
        assert_eq!(continuation.table_offset, 0x1B88_FCE2);
        assert_eq!(continuation.table_prefix_bytes, 2);
    }

    #[test]
    fn parses_aux_direct_descriptor_layout() {
        let raw = [
            0x00, 0x00, 0x00, 0x00, 0x4D, 0x00, 0x02, 0x18, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xB1, 0x29, 0x85,
            0xF1,
        ];
        assert_eq!(
            parse_aux_direct_descriptor(&raw),
            Some((77, 0x0002_1840, 0x00))
        );
    }

    #[test]
    fn parses_direct_descriptor_run_layout() {
        let raw = [
            0xDB, 0x00, 0x00, 0x8B, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x0F, 0x88, 0x4F, 0xC8, 0x00, 0x00, 0x00,
            0x35,
        ];
        assert_eq!(
            parse_direct_descriptor_run_layout(&raw),
            Some((219, 0x0000_8BC0, 0x35))
        );
    }

    #[test]
    fn parses_prefixed_direct_descriptor_run_layout() {
        let raw = [
            0x00, 0x00, 0x32, 0xCB, 0x00, 0x00, 0x19, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x47, 0xC6, 0x41, 0xFA,
            0x00,
        ];
        assert_eq!(
            parse_prefixed_direct_descriptor_run_layout(&raw),
            Some((203, 0x0000_1980, 0x32))
        );
    }

    #[test]
    fn parses_aux_indirect_descriptor_ref() {
        let raw = [
            0x01, 0x00, 0x00, 0x00, 0x01, 0xB2, 0x04, 0xE7, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xD0, 0xE2, 0x90,
            0xA7,
        ];
        assert_eq!(parse_aux_indirect_descriptor_ref(&raw), Some(0x3204_E7F0));
    }

    #[test]
    fn parses_aux_second_level_layout_c() {
        let raw = [
            0x00, 0x00, 0xFE, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x43, 0x31, 0xBB, 0x74, 0x00, 0x00, 0x00, 0x11,
            0x38,
        ];
        assert_eq!(
            parse_aux_second_level_layout_c(&raw),
            Some((56, 0x0000_FE40, 0x11))
        );
    }

    #[test]
    fn parses_aux_second_level_layout_d() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0xCB, 0x39, 0x50, 0x39, 0x00, 0x00, 0x00, 0x37, 0x9A, 0x00,
            0x02, 0x3E, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_d(&raw),
            Some((55, 0x0002_3EA0, 0x9A))
        );
    }

    #[test]
    fn parses_aux_second_level_layout_e() {
        let raw = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xD0, 0xCD,
            0x8B, 0xB6, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x22, 0xC0, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_e(&raw),
            Some((3, 0x0000_22C0, 0x01))
        );
    }

    #[test]
    fn continuation_entry_decodes_big_endian_u64() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(&shard, [0x00, 0x00, 0x00, 0x01, 0xCC, 0x56, 0x4B, 0x16])
            .expect("shard should write");

        let value = read_continuation_chunk_ref(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU64,
        )
        .expect("u64 continuation should decode");
        assert_eq!(value, 0x0000_0001_CC56_4B16);
    }

    #[test]
    fn continuation_entry_decodes_padded_u48() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(&shard, [0x00, 0x02, 0xCF, 0xCF, 0xB4, 0x55, 0x00, 0x00])
            .expect("shard should write");

        let value = read_continuation_chunk_ref(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU48WithTrailingPadding,
        )
        .expect("u48 continuation should decode");
        assert_eq!(value, 0x0000_02CF_CFB4_55);
    }

    #[test]
    fn continuation_entry_decodes_tagged_u32() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(&shard, [0x8F, 0x79, 0x06, 0xE1, 0x00, 0x00, 0x00, 0x01])
            .expect("shard should write");

        let value = read_continuation_chunk_ref(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU32WithTrailingOne,
        )
        .expect("tagged u32 continuation should decode");
        assert_eq!(value, 0x0000_0000_8F79_06E1);
    }

    #[test]
    fn padded_u48_entry_can_chain_to_next_continuation() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(
            &shard,
            [
                0x00, 0x02, 0xCF, 0xCF, 0xC0, 0x91, 0x74, 0x00, 0x00, 0x00, 0x70, 0xD8, 0xFC, 0xF2,
            ],
        )
        .expect("shard should write");

        let entry = read_continuation_chunk_ref_entry(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU48WithTrailingPadding,
        )
        .expect("chained continuation entry should decode");
        assert_eq!(entry.chunk_ref, 0x0000_02CF_CFC0_91);
        assert_eq!(entry.next_entry_offset, 6);
        assert_eq!(
            entry.next_continuation,
            Some(FileChunkContinuation {
                table_offset: 0x70D8_FCF2,
                table_prefix_bytes: 0,
            })
        );
    }

    #[test]
    fn tagged_u32_entry_can_chain_to_next_continuation() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(
            &shard,
            [
                0x8F, 0x79, 0x06, 0xE1, 0x74, 0x00, 0x00, 0x00, 0x9B, 0x88, 0xFC, 0xE2,
            ],
        )
        .expect("shard should write");

        let entry = read_continuation_chunk_ref_entry(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU32WithTrailingOne,
        )
        .expect("tagged u32 continuation should chain");

        let expected_continuation = FileChunkContinuation {
            table_offset: 0x1B88_FCE2,
            table_prefix_bytes: 2,
        };
        assert_eq!(entry.chunk_ref, 0x0000_0000_8F79_06E1);
        assert_eq!(entry.next_entry_offset, 4);
        assert_eq!(entry.next_continuation, Some(expected_continuation));
    }

    #[test]
    fn resolves_aux_chunk_ref_from_first_level_layout_e() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_data_dir).expect("bucket_data dir should create");

        let raw_descriptor = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xAA, 0xBB,
            0xCC, 0xDD, 0x00, 0x00, 0x00, 0x4B, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        std::fs::write(chunk_index_dir.join("0.idx"), raw_descriptor)
            .expect("chunk index shard should write");

        let bucket_bytes = b"test";
        std::fs::write(bucket_data_dir.join("3.bucket"), bucket_bytes)
            .expect("bucket data should write");
        let checksum = Md5::digest(bucket_bytes);

        let mut index_entry = Vec::with_capacity(28);
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&0_u32.to_be_bytes());
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&checksum);
        std::fs::write(bucket_data_dir.join("3.index"), index_entry)
            .expect("bucket index should write");

        let resolved = resolve_aux_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("aux ref should resolve");
        assert_eq!(resolved.bucket_id, 3);
        assert_eq!(resolved.flags, 0x01);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
    }
}
