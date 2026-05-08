use crate::hyper::storage::BackupStorage;
use eyre::Context;
use eyre::Result;
use eyre::bail;
use std::fmt::Write as FmtWrite;
use std::path::Path;
use tracing::debug;
#[cfg(feature = "tracy")]
use tracing::debug_span;

const SHARD_SIZE_BYTES: u64 = 8 * 1024 * 1024;
const VIRTUAL_FILE_RECORD_LEN: usize = 56;
const FILE_CHUNK_HEADER_LEN: usize = 12;
const CHUNK_INDEX_DESCRIPTOR_LEN: usize = 29;
const POOL_INDEX_ENTRY_LEN_LEGACY: usize = 28;
const POOL_INDEX_ENTRY_LEN_LAYOUT_D: usize = 32;
const BUCKET_SEGMENT_BITS: u16 = 11;
const BUCKET_ID_MASK: u16 = (1_u16 << BUCKET_SEGMENT_BITS) - 1;
const COMPACT_FILE_CHUNK_KIND: u32 = 0x01;
const REGULAR_FILE_CHUNK_KIND: u32 = 0x89;
const REGULAR_FILE_CHUNK_KIND_WITH_AUX_FLAG: u32 = 0x99;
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
    BigEndianU56WithTrailingZero,
    BigEndianU32WithTrailingOne,
    BigEndianU32WithTrailingTwo,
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
    pub trailer: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BucketIndexEntryLayout {
    Legacy28,
    LayoutD32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BucketEntryCandidate {
    bucket_segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
    flags: u8,
    entry_layout: BucketIndexEntryLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChunkRef {
    pub bucket_segment_id: u32,
    pub bucket_id: u32,
    pub flags: u8,
    pub version_id: Option<u32>,
    pub compression_type: Option<u8>,
    pub index_entry: BucketIndexEntry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkRefResolution {
    Data(ResolvedChunkRef),
    Skip,
}

/// # Errors
///
/// This function will return an error if the virtual-file shard cannot be read
/// or if the record cannot be decoded.
pub fn read_virtual_file_record(
    storage: &BackupStorage,
    index_dir: &Path,
    off_virtual_file: u64,
) -> Result<VirtualFileRecord> {
    let bytes = read_sharded_bytes(
        storage,
        index_dir,
        off_virtual_file,
        VIRTUAL_FILE_RECORD_LEN,
    )?;
    Ok(VirtualFileRecord {
        file_chunk_index_id: u16::from_be_bytes([bytes[48], bytes[49]]),
        file_chunk_offset: u32::from_be_bytes([bytes[52], bytes[53], bytes[54], bytes[55]]),
    })
}

/// # Errors
///
/// This function will return an error if the file-chunk shard cannot be read,
/// if the record kind is unsupported, or if the chunk-reference list is malformed.
pub fn read_file_chunk_record(
    storage: &BackupStorage,
    index_dir: &Path,
    file_chunk_offset: u64,
) -> Result<FileChunkRecord> {
    let header = read_sharded_bytes(storage, index_dir, file_chunk_offset, FILE_CHUNK_HEADER_LEN)?;
    let kind = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if !is_supported_file_chunk_kind(kind) {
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
        storage,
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

fn is_supported_file_chunk_kind(kind: u32) -> bool {
    kind == COMPACT_FILE_CHUNK_KIND
        || kind == REGULAR_FILE_CHUNK_KIND
        || kind == REGULAR_FILE_CHUNK_KIND_WITH_AUX_FLAG
}

/// # Errors
///
/// This function will return an error if the sharded chunk-index descriptor
/// cannot be read or decoded.
pub fn read_chunk_index_descriptor(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    chunk_index_global_offset: u64,
) -> Result<ChunkIndexDescriptor> {
    let bytes = read_sharded_bytes(
        storage,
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
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    bucket_segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
) -> Result<BucketIndexEntry> {
    read_bucket_index_entry_with_layout(
        storage,
        bucket_data_dir,
        bucket_segment_id,
        bucket_id,
        bucket_index_offset,
        BucketIndexEntryLayout::Legacy28,
    )
}

fn read_bucket_index_entry_with_layout(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    bucket_segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
    entry_layout: BucketIndexEntryLayout,
) -> Result<BucketIndexEntry> {
    let index_path = bucket_data_dir
        .join(bucket_segment_id.to_string())
        .join(format!("{bucket_id}.index"));
    let entry_len = match entry_layout {
        BucketIndexEntryLayout::Legacy28 => POOL_INDEX_ENTRY_LEN_LEGACY,
        BucketIndexEntryLayout::LayoutD32 => POOL_INDEX_ENTRY_LEN_LAYOUT_D,
    };
    let bytes = read_file_bytes_at(
        storage,
        &index_path,
        u64::from(bucket_index_offset),
        entry_len,
    )?;
    let mut checksum = [0_u8; 16];
    checksum.copy_from_slice(&bytes[12..28]);

    let trailer = (entry_layout == BucketIndexEntryLayout::LayoutD32)
        .then(|| u32::from_be_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]));

    Ok(BucketIndexEntry {
        chunk_size: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        bucket_offset: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        original_size: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        checksum,
        trailer,
    })
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "layout D trailer CRC behavior is still covered by tests"
    )
)]
fn layout_d_record_trailer_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg() & 0xEDB8_8320;
            crc = (crc >> 1) ^ mask;
        }
    }
    !crc
}

/// # Errors
///
/// This function will return an error if the bucket file cannot be read.
pub fn read_bucket_chunk_bytes(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    bucket_segment_id: u32,
    bucket_id: u32,
    bucket_offset: u32,
    chunk_size: u32,
) -> Result<Vec<u8>> {
    #[cfg(feature = "tracy")]
    let _span = debug_span!("read_bucket_chunk_bytes").entered();

    let bucket_path = bucket_data_dir
        .join(bucket_segment_id.to_string())
        .join(format!("{bucket_id}.bucket"));
    {
        #[cfg(feature = "tracy")]
        let _span = debug_span!("read_bucket_file_range").entered();
        read_file_bytes_at(
            storage,
            &bucket_path,
            u64::from(bucket_offset),
            usize::try_from(chunk_size)?,
        )
    }
}

/// # Errors
///
/// This function will return an error if the standard chunk-index descriptor or
/// bucket entry cannot be read.
pub fn resolve_chunk_ref(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
) -> Result<ChunkRefResolution> {
    resolve_chunk_ref_cancellable(storage, chunk_index_dir, bucket_data_dir, chunk_ref, || {
        false
    })
}

/// # Errors
///
/// This function will return an error if chunk resolution is cancelled or if the
/// chunk descriptor bytes cannot be resolved into a concrete bucket entry.
pub fn resolve_chunk_ref_cancellable(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
    mut should_cancel: impl FnMut() -> bool,
) -> Result<ChunkRefResolution> {
    resolve_chunk_ref_with_cancel(
        storage,
        chunk_index_dir,
        bucket_data_dir,
        chunk_ref,
        &mut should_cancel,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "chunk descriptor decoding is intentionally linear so layout probes stay in one place"
)]
fn resolve_chunk_ref_with_cancel<F: FnMut() -> bool>(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
    should_cancel: &mut F,
) -> Result<ChunkRefResolution> {
    check_chunk_ref_cancelled(chunk_ref, should_cancel)?;
    let raw = read_chunk_index_descriptor_bytes(storage, chunk_index_dir, chunk_ref)?;
    debug!(chunk_ref, raw = %format_hex_bytes(&raw), "Resolving chunk descriptor");

    if let Some(resolved) = parse_segmented_aux_direct_descriptor(&raw)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        debug!(
            chunk_ref,
            "Resolved chunk descriptor through first.segmented_aux_direct"
        );
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_standard_descriptor(&raw)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        debug!(
            chunk_ref,
            "Resolved chunk descriptor through first.standard"
        );
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_direct_descriptor_run_layout(&raw)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        debug!(
            chunk_ref,
            "Resolved chunk descriptor through first.direct_run"
        );
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_prefixed_direct_descriptor_run_layout(&raw)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        debug!(
            chunk_ref,
            "Resolved chunk descriptor through first.prefixed_direct_run"
        );
        return Ok(ChunkRefResolution::Data(resolved));
    }

    check_chunk_ref_cancelled(chunk_ref, should_cancel)?;
    if let Some(second_level_ref) = parse_aux_indirect_descriptor_ref(&raw)
        && let Ok(second_level) =
            read_chunk_index_descriptor_bytes(storage, chunk_index_dir, second_level_ref)
    {
        debug!(
            chunk_ref,
            second_level_ref,
            second_level = %format_hex_bytes(&second_level),
            "Resolving second-level chunk descriptor"
        );
        check_chunk_ref_cancelled(chunk_ref, should_cancel)?;
        if let Some(resolved) =
            parse_segmented_aux_direct_descriptor(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            debug!(
                chunk_ref,
                second_level_ref, "Resolved chunk descriptor through second.segmented_aux_direct"
            );
            return Ok(ChunkRefResolution::Data(resolved));
        }

        if let Some(candidate) = parse_aux_second_level_layout_f(&second_level)
            && candidate.1 < 0x40
        {
            debug!(
                chunk_ref,
                second_level_ref, "Resolved chunk descriptor through second.layout_f_skip"
            );
            return Ok(ChunkRefResolution::Skip);
        }

        if let Some(resolved) = parse_aux_second_level_layout_c(&second_level)
            .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
        {
            debug!(
                chunk_ref,
                second_level_ref, "Resolved chunk descriptor through second.layout_c"
            );
            return Ok(ChunkRefResolution::Data(resolved));
        }

        if let Some(candidate) = parse_aux_second_level_layout_e(&second_level) {
            if let Some(resolved) =
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            {
                debug!(
                    chunk_ref,
                    second_level_ref, "Resolved chunk descriptor through second.layout_e"
                );
                return Ok(ChunkRefResolution::Data(resolved));
            }
        } else if let Some(resolved) =
            parse_aux_second_level_layout_d(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            debug!(
                chunk_ref,
                second_level_ref, "Resolved chunk descriptor through second.layout_d"
            );
            return Ok(ChunkRefResolution::Data(resolved));
        }

        check_chunk_ref_cancelled(chunk_ref, should_cancel)?;
    }

    bail!("Unsupported chunk descriptor at offset {chunk_ref}")
}

fn check_chunk_ref_cancelled<F: FnMut() -> bool>(
    chunk_ref: u64,
    should_cancel: &mut F,
) -> Result<()> {
    if should_cancel() {
        bail!("operation cancelled while resolving chunk ref 0x{chunk_ref:X}");
    }
    Ok(())
}

/// # Errors
///
/// This function will return an error if the observed continuation layouts
/// cannot be resolved into a concrete bucket entry.
pub fn resolve_aux_chunk_ref(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
) -> Result<ChunkRefResolution> {
    let first_level = read_chunk_index_descriptor_bytes(storage, chunk_index_dir, chunk_ref)?;

    if let Some(resolved) = parse_segmented_aux_direct_descriptor(&first_level)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_standard_descriptor(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_prefixed_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(resolved) = parse_aux_second_level_layout_c(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(candidate) = parse_aux_second_level_layout_e(&first_level) {
        if let Some(resolved) = resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
        {
            return Ok(ChunkRefResolution::Data(resolved));
        }
    } else if let Some(resolved) = parse_aux_second_level_layout_d(&first_level)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        return Ok(ChunkRefResolution::Data(resolved));
    }

    if let Some(second_level_ref) = parse_aux_indirect_descriptor_ref(&first_level)
        && let Ok(second_level) =
            read_chunk_index_descriptor_bytes(storage, chunk_index_dir, second_level_ref)
    {
        if let Some(resolved) =
            parse_segmented_aux_direct_descriptor(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            return Ok(ChunkRefResolution::Data(resolved));
        }

        if let Some(resolved) = parse_standard_descriptor(&second_level)
            .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
        {
            return Ok(ChunkRefResolution::Data(resolved));
        }

        if let Some(candidate) = parse_aux_second_level_layout_f(&second_level)
            && candidate.1 < 0x40
        {
            return Ok(ChunkRefResolution::Skip);
        }

        if let Some(resolved) = parse_aux_second_level_layout_c(&second_level)
            .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
        {
            return Ok(ChunkRefResolution::Data(resolved));
        }

        if let Some(candidate) = parse_aux_second_level_layout_e(&second_level) {
            if let Some(resolved) =
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            {
                return Ok(ChunkRefResolution::Data(resolved));
            }
        } else if let Some(resolved) =
            parse_aux_second_level_layout_d(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            return Ok(ChunkRefResolution::Data(resolved));
        }
    }

    bail!("Unsupported auxiliary chunk descriptor at offset {chunk_ref}")
}

/// # Errors
///
/// This function will return an error if the sharded index entry cannot be read.
pub fn read_continuation_chunk_ref(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
    encoding: ContinuationEntryEncoding,
) -> Result<u64> {
    let bytes = read_sharded_bytes(storage, index_dir, global_offset, 8)?;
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
        ContinuationEntryEncoding::BigEndianU56WithTrailingZero => {
            if bytes[7] != 0 {
                bail!(
                    "Malformed u56 continuation entry at offset {global_offset}: trailing byte is {:02X}",
                    bytes[7],
                );
            }

            Ok(u64::from_be_bytes([
                0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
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
        ContinuationEntryEncoding::BigEndianU32WithTrailingTwo => {
            if bytes[4] != 0 || bytes[5] != 0 || bytes[6] != 0 || bytes[7] != 2 {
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
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
    encoding: ContinuationEntryEncoding,
) -> Result<ContinuationChunkRefRead> {
    match encoding {
        ContinuationEntryEncoding::BigEndianU64 => {
            read_u64_continuation_chunk_ref_entry(storage, index_dir, global_offset)
        }
        ContinuationEntryEncoding::BigEndianU48WithTrailingPadding => {
            read_u48_continuation_chunk_ref_entry(storage, index_dir, global_offset)
        }
        ContinuationEntryEncoding::BigEndianU56WithTrailingZero => {
            read_u56_continuation_chunk_ref_entry(storage, index_dir, global_offset)
        }
        ContinuationEntryEncoding::BigEndianU32WithTrailingOne => {
            read_u32_continuation_chunk_ref_entry(storage, index_dir, global_offset, 1)
        }
        ContinuationEntryEncoding::BigEndianU32WithTrailingTwo => {
            read_u32_continuation_chunk_ref_entry(storage, index_dir, global_offset, 2)
        }
    }
}

fn read_u64_continuation_chunk_ref_entry(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
) -> Result<ContinuationChunkRefRead> {
    let chunk_ref = read_continuation_chunk_ref(
        storage,
        index_dir,
        global_offset,
        ContinuationEntryEncoding::BigEndianU64,
    )?;
    Ok(ContinuationChunkRefRead {
        chunk_ref,
        next_entry_offset: global_offset + 8,
        next_continuation: read_continuation_marker(storage, index_dir, global_offset + 8)?,
    })
}

fn read_u48_continuation_chunk_ref_entry(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
) -> Result<ContinuationChunkRefRead> {
    let bytes = read_sharded_bytes(storage, index_dir, global_offset, 8)?;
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

    let Some(next_continuation) = read_continuation_marker(storage, index_dir, global_offset + 6)?
    else {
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

fn read_u56_continuation_chunk_ref_entry(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
) -> Result<ContinuationChunkRefRead> {
    let bytes = read_sharded_bytes(storage, index_dir, global_offset, 8)?;
    let chunk_ref = u64::from_be_bytes([
        0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
    ]);

    if bytes[7] == 0 {
        return Ok(ContinuationChunkRefRead {
            chunk_ref,
            next_entry_offset: global_offset + 8,
            next_continuation: None,
        });
    }

    let Some(next_continuation) = read_continuation_marker(storage, index_dir, global_offset + 7)?
    else {
        bail!(
            "Malformed u56 continuation entry at offset {global_offset}: trailing byte is {:02X}",
            bytes[7],
        );
    };

    Ok(ContinuationChunkRefRead {
        chunk_ref,
        next_entry_offset: global_offset + 7,
        next_continuation: Some(next_continuation),
    })
}

fn read_u32_continuation_chunk_ref_entry(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
    terminal_tag: u8,
) -> Result<ContinuationChunkRefRead> {
    let bytes = read_sharded_bytes(storage, index_dir, global_offset, 8)?;
    let chunk_ref = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));

    if bytes[4] == 0 && bytes[5] == 0 && bytes[6] == 0 && bytes[7] == terminal_tag {
        return Ok(ContinuationChunkRefRead {
            chunk_ref,
            next_entry_offset: global_offset + 8,
            next_continuation: None,
        });
    }

    let Some(next_continuation) = read_continuation_marker(storage, index_dir, global_offset + 4)?
    else {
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

fn read_continuation_marker(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
) -> Result<Option<FileChunkContinuation>> {
    let marker_bytes = read_sharded_bytes(storage, index_dir, global_offset, 8)?;
    Ok(parse_file_chunk_continuation(u64::from_be_bytes([
        marker_bytes[0],
        marker_bytes[1],
        marker_bytes[2],
        marker_bytes[3],
        marker_bytes[4],
        marker_bytes[5],
        marker_bytes[6],
        marker_bytes[7],
    ])))
}

/// # Errors
///
/// This function will return an error if the continuation table cannot be read
/// or if its entry encoding is not one of the observed formats.
pub fn detect_continuation_entry_encoding(
    storage: &BackupStorage,
    index_dir: &Path,
    table_offset: u64,
) -> Result<ContinuationEntryEncoding> {
    let bytes = read_sharded_bytes(storage, index_dir, table_offset, 16)?;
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

    if bytes[7] == 0 && bytes[15] == 0 {
        let first_u56 = u64::from_be_bytes([
            0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
        ]);
        let second_u56 = u64::from_be_bytes([
            0, bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
        ]);
        if second_u56.checked_sub(first_u56) == Some(29) {
            return Ok(ContinuationEntryEncoding::BigEndianU56WithTrailingZero);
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

    if bytes[4] == 0
        && bytes[5] == 0
        && bytes[6] == 0
        && bytes[7] == 2
        && bytes[12] == 0
        && bytes[13] == 0
        && bytes[14] == 0
        && bytes[15] == 2
    {
        let first_u32 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let second_u32 = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if second_u32.checked_sub(first_u32) == Some(29) {
            return Ok(ContinuationEntryEncoding::BigEndianU32WithTrailingTwo);
        }
    }

    bail!("Unsupported continuation table encoding at offset {table_offset}")
}

#[must_use]
pub fn has_shard_at_offset(storage: &BackupStorage, index_dir: &Path, global_offset: u64) -> bool {
    let shard = global_offset / SHARD_SIZE_BYTES;
    storage
        .try_metadata(&index_dir.join(format!("{shard}.idx")))
        .is_ok_and(|metadata| metadata.is_some_and(|metadata| metadata.is_file()))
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

fn read_chunk_index_descriptor_bytes(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    chunk_ref: u64,
) -> Result<Vec<u8>> {
    read_sharded_bytes(
        storage,
        chunk_index_dir,
        chunk_ref,
        CHUNK_INDEX_DESCRIPTOR_LEN,
    )
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn format_resolved_branch(branch: &str, resolved: &ResolvedChunkRef) -> String {
    let mut summary = format!(
        "resolved_by={branch} bucket={}/{} bucket_off=0x{:X} chunk_size={} original_size={} flags=0x{:02X}",
        resolved.bucket_segment_id,
        resolved.bucket_id,
        resolved.index_entry.bucket_offset,
        resolved.index_entry.chunk_size,
        resolved.index_entry.original_size,
        resolved.flags,
    );

    if let Some(version_id) = resolved.version_id {
        let _ = write!(summary, " version_id={version_id}");
    }

    if let Some(compression_type) = resolved.compression_type {
        let _ = write!(summary, " compression_type={compression_type}");
    }

    summary
}

/// # Errors
///
/// This function will return an error if the chunk descriptor bytes cannot be
/// read from the sharded chunk-index files.
pub fn explain_chunk_ref_resolution(
    storage: &BackupStorage,
    chunk_index_dir: &Path,
    bucket_data_dir: &Path,
    chunk_ref: u64,
) -> Result<String> {
    let first_level = read_chunk_index_descriptor_bytes(storage, chunk_index_dir, chunk_ref)?;
    let mut parts = vec![
        format!("chunk_ref=0x{chunk_ref:X}"),
        format!("first_level={}", format_hex_bytes(&first_level)),
    ];

    if let Some(resolved) = parse_segmented_aux_direct_descriptor(&first_level)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch(
            "first.segmented_aux_direct",
            &resolved,
        ));
        return Ok(parts.join(" | "));
    }

    if let Some(resolved) = parse_standard_descriptor(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch("first.standard", &resolved));
        return Ok(parts.join(" | "));
    }

    if let Some(resolved) = parse_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch("first.direct_run", &resolved));
        return Ok(parts.join(" | "));
    }

    if let Some(resolved) = parse_prefixed_direct_descriptor_run_layout(&first_level)
        .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch(
            "first.prefixed_direct_run",
            &resolved,
        ));
        return Ok(parts.join(" | "));
    }

    if let Some(resolved) = parse_aux_second_level_layout_d(&first_level)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch("first.layout_d", &resolved));
        return Ok(parts.join(" | "));
    }

    if let Some(resolved) = parse_aux_second_level_layout_e(&first_level)
        .and_then(|candidate| resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate))
    {
        parts.push(format_resolved_branch("first.layout_e", &resolved));
        return Ok(parts.join(" | "));
    }

    if let Some(second_level_ref) = parse_aux_indirect_descriptor_ref(&first_level) {
        parts.push(format!("second_level_ref=0x{second_level_ref:X}"));
        let second_level =
            read_chunk_index_descriptor_bytes(storage, chunk_index_dir, second_level_ref)?;
        parts.push(format!("second_level={}", format_hex_bytes(&second_level)));

        if let Some(resolved) =
            parse_segmented_aux_direct_descriptor(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            parts.push(format_resolved_branch(
                "second.segmented_aux_direct",
                &resolved,
            ));
            return Ok(parts.join(" | "));
        }

        if let Some(resolved) = parse_standard_descriptor(&second_level)
            .and_then(|candidate| resolve_bucket_entry(storage, bucket_data_dir, candidate))
        {
            parts.push(format_resolved_branch("second.standard", &resolved));
            return Ok(parts.join(" | "));
        }

        if let Some(candidate) = parse_aux_second_level_layout_f(&second_level)
            && candidate.1 < 0x40
        {
            parts.push(format!(
                "resolved_by=second.layout_f_skip bucket={} index_off=0x{:X} flags=0x{:02X}",
                candidate.0, candidate.1, candidate.2,
            ));
            return Ok(parts.join(" | "));
        }

        if let Some(resolved) =
            parse_aux_second_level_layout_d(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            parts.push(format_resolved_branch("second.layout_d", &resolved));
            return Ok(parts.join(" | "));
        }

        if let Some(resolved) =
            parse_aux_second_level_layout_e(&second_level).and_then(|candidate| {
                resolve_segmented_bucket_entry(storage, bucket_data_dir, candidate)
            })
        {
            parts.push(format_resolved_branch("second.layout_e", &resolved));
            return Ok(parts.join(" | "));
        }
    }

    parts.push("resolved_by=unresolved".to_string());
    Ok(parts.join(" | "))
}

fn parse_segmented_aux_direct_descriptor(raw: &[u8]) -> Option<BucketEntryCandidate> {
    if raw.len() < 9 || raw[0] != 0 || raw[1] != 0 || raw[2] != 0 {
        return None;
    }

    let packed = u16::from_be_bytes([raw[3], raw[4]]);
    Some(bucket_entry_candidate(
        u32::from(packed >> BUCKET_SEGMENT_BITS),
        u32::from(packed & BUCKET_ID_MASK),
        u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]),
        raw[0],
    ))
}

#[cfg(test)]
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

    if raw.len() >= CHUNK_INDEX_DESCRIPTOR_LEN && raw[0] & 1 != 0 {
        let pointer = u64::from_be_bytes([
            raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7], raw[8],
        ]);
        if pointer != 0 {
            return Some(pointer);
        }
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

fn parse_aux_second_level_layout_d(raw: &[u8]) -> Option<BucketEntryCandidate> {
    if raw.len() < 17 {
        return None;
    }

    let bucket_id = u32::from(raw[11]);
    let descriptor_offset = u32::from_be_bytes([raw[13], raw[14], raw[15], raw[16]]);

    Some(BucketEntryCandidate {
        bucket_segment_id: u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
        bucket_id,
        bucket_index_offset: layout_d_prepared_record_offset(raw, bucket_id, descriptor_offset)?,
        flags: raw[12],
        entry_layout: BucketIndexEntryLayout::LayoutD32,
    })
}

fn layout_d_prepared_record_offset(
    raw: &[u8],
    bucket_id: u32,
    descriptor_offset: u32,
) -> Option<u32> {
    if raw[4..8] == [0xCF, 0x46, 0x7F, 0x23] {
        return descriptor_offset.checked_add(bucket_id.checked_mul(0x6C0)?);
    }

    Some(descriptor_offset)
}

fn parse_aux_second_level_layout_e(raw: &[u8]) -> Option<BucketEntryCandidate> {
    if raw.len() < 25 {
        return None;
    }

    if raw[0..11].iter().all(|byte| *byte == 0)
        && raw[11] != 0
        && raw[20] != 0
        && raw[21..].iter().all(|byte| *byte == 0)
    {
        return Some(BucketEntryCandidate {
            bucket_segment_id: 0,
            bucket_id: u32::from(raw[20]),
            bucket_index_offset: 0,
            flags: raw[11],
            entry_layout: BucketIndexEntryLayout::Legacy28,
        });
    }

    let legacy = BucketEntryCandidate {
        bucket_segment_id: u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]),
        bucket_id: u32::from(raw[20]),
        bucket_index_offset: u32::from_be_bytes([raw[21], raw[22], raw[23], raw[24]]),
        flags: raw[11],
        entry_layout: BucketIndexEntryLayout::LayoutD32,
    };
    if legacy.bucket_id != 0 {
        return Some(legacy);
    }

    if raw[9..13].iter().all(|byte| *byte == 0)
        && raw[17..].iter().all(|byte| *byte == 0)
        && raw[13] != 0
    {
        let bucket_id = u32::from(raw[13]);
        let packed_cursor = u32::from_be_bytes([0, raw[14], raw[15], raw[16]]);
        if let Some(cursor_base) = bucket_id
            .checked_add(4)
            .and_then(|value| value.checked_shl(16))
        {
            let cursor_base = cursor_base | 0x1720;
            if let Some(bucket_index_offset) = packed_cursor
                .checked_sub(cursor_base)
                .and_then(|value| value.checked_div(0x1D))
                .and_then(|value| value.checked_mul(0x20))
            {
                return Some(BucketEntryCandidate {
                    bucket_segment_id: u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
                    bucket_id,
                    bucket_index_offset,
                    flags: raw[8],
                    entry_layout: BucketIndexEntryLayout::LayoutD32,
                });
            }
        }
    }

    if raw[0..4] == [0, 0, 0, 1]
        && raw[8] != 0
        && raw[9..13].iter().all(|byte| *byte == 0)
        && raw[13] != 0
        && raw[14] != 0
        && raw[17..].iter().all(|byte| *byte == 0)
    {
        let cursor = u32::from(u16::from_be_bytes([raw[15], raw[16]]));
        let bucket_index_offset = cursor.checked_add(0x1F)? & !0x1F;
        return Some(BucketEntryCandidate {
            bucket_segment_id: u32::from(raw[14]),
            bucket_id: u32::from(raw[13]),
            bucket_index_offset,
            flags: raw[8],
            entry_layout: BucketIndexEntryLayout::LayoutD32,
        });
    }

    None
}

fn parse_aux_second_level_layout_f(raw: &[u8]) -> Option<(u32, u32, u8)> {
    if raw.len() < 25 {
        return None;
    }

    if raw[0] != 0
        || raw[1] != 0
        || raw[2] != 0
        || raw[5] != 0
        || raw[9..16].iter().any(|byte| *byte != 0)
        || raw[17..24].iter().any(|byte| *byte != 0)
        || raw[24] != 1
    {
        return None;
    }

    Some((
        u32::from(raw[6]),
        u32::from(u16::from_be_bytes([raw[7], raw[8]])),
        raw[4],
    ))
}

fn bucket_entry_candidate(
    bucket_segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
    flags: u8,
) -> BucketEntryCandidate {
    BucketEntryCandidate {
        bucket_segment_id,
        bucket_id,
        bucket_index_offset,
        flags,
        entry_layout: BucketIndexEntryLayout::Legacy28,
    }
}

fn resolve_bucket_entry(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    candidate: (u32, u32, u8),
) -> Option<ResolvedChunkRef> {
    let (bucket_id, bucket_index_offset, flags) = candidate;
    resolve_segmented_bucket_entry(
        storage,
        bucket_data_dir,
        bucket_entry_candidate(0, bucket_id, bucket_index_offset, flags),
    )
}

fn resolve_segmented_bucket_entry(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    candidate: BucketEntryCandidate,
) -> Option<ResolvedChunkRef> {
    let candidate = normalize_bucket_entry_candidate(storage, bucket_data_dir, candidate)?;

    if candidate.bucket_id == 0 {
        return None;
    }

    match read_bucket_index_entry_with_layout(
        storage,
        bucket_data_dir,
        candidate.bucket_segment_id,
        candidate.bucket_id,
        candidate.bucket_index_offset,
        candidate.entry_layout,
    ) {
        Ok(index_entry)
            if index_entry.chunk_size > 0
                && index_entry.original_size > 0
                && bucket_entry_fits(
                    storage,
                    bucket_data_dir,
                    candidate.bucket_segment_id,
                    candidate.bucket_id,
                    &index_entry,
                ) =>
        {
            debug!(
                bucket_segment_id = candidate.bucket_segment_id,
                bucket_id = candidate.bucket_id,
                bucket_index_offset = candidate.bucket_index_offset,
                flags = candidate.flags,
                entry_layout = ?candidate.entry_layout,
                chunk_size = index_entry.chunk_size,
                bucket_offset = index_entry.bucket_offset,
                original_size = index_entry.original_size,
                trailer = index_entry.trailer,
                "Accepted bucket index record candidate"
            );
            Some(ResolvedChunkRef {
                bucket_segment_id: candidate.bucket_segment_id,
                bucket_id: candidate.bucket_id,
                flags: candidate.flags,
                version_id: None,
                compression_type: None,
                index_entry,
            })
        }
        Ok(index_entry) => {
            debug!(
                bucket_segment_id = candidate.bucket_segment_id,
                bucket_id = candidate.bucket_id,
                bucket_index_offset = candidate.bucket_index_offset,
                flags = candidate.flags,
                entry_layout = ?candidate.entry_layout,
                chunk_size = index_entry.chunk_size,
                bucket_offset = index_entry.bucket_offset,
                original_size = index_entry.original_size,
                trailer = index_entry.trailer,
                "Rejected bucket index record candidate"
            );
            None
        }
        Err(error) => {
            debug!(
                bucket_segment_id = candidate.bucket_segment_id,
                bucket_id = candidate.bucket_id,
                bucket_index_offset = candidate.bucket_index_offset,
                flags = candidate.flags,
                entry_layout = ?candidate.entry_layout,
                error = %error,
                "Failed to read bucket index record candidate"
            );
            None
        }
    }
}

fn normalize_bucket_entry_candidate(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    mut candidate: BucketEntryCandidate,
) -> Option<BucketEntryCandidate> {
    if candidate.bucket_id == 0 || candidate.entry_layout != BucketIndexEntryLayout::LayoutD32 {
        return Some(candidate);
    }

    for _ in 0..1024 {
        let index_path = bucket_data_dir
            .join(candidate.bucket_segment_id.to_string())
            .join(format!("{}.index", candidate.bucket_id));
        let index_len = storage.try_metadata(&index_path).ok()??.len();
        let index_len = u32::try_from(index_len).ok()?;
        if candidate.bucket_index_offset < index_len {
            return Some(candidate);
        }

        candidate.bucket_index_offset = candidate.bucket_index_offset.checked_sub(index_len)?;
        candidate.bucket_id = candidate.bucket_id.checked_add(1)?;
    }

    None
}

fn bucket_entry_fits(
    storage: &BackupStorage,
    bucket_data_dir: &Path,
    bucket_segment_id: u32,
    bucket_id: u32,
    index_entry: &BucketIndexEntry,
) -> bool {
    let bucket_path = bucket_data_dir
        .join(bucket_segment_id.to_string())
        .join(format!("{bucket_id}.bucket"));
    let Ok(Some(metadata)) = storage.try_metadata(&bucket_path) else {
        return false;
    };

    let chunk_end = u64::from(index_entry.bucket_offset) + u64::from(index_entry.chunk_size);
    chunk_end <= metadata.len()
}

fn read_sharded_bytes(
    storage: &BackupStorage,
    index_dir: &Path,
    global_offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let mut remaining = len;
    let mut offset = global_offset;
    let mut output = Vec::with_capacity(len);

    while remaining > 0 {
        let shard = offset / SHARD_SIZE_BYTES;
        let local = offset % SHARD_SIZE_BYTES;
        let shard_path = index_dir.join(format!("{shard}.idx"));
        let bytes_in_shard = usize::try_from((SHARD_SIZE_BYTES - local).min(remaining as u64))?;
        let bytes = read_file_bytes_at(storage, &shard_path, local, bytes_in_shard)?;
        output.extend_from_slice(&bytes);
        remaining -= bytes_in_shard;
        offset += u64::try_from(bytes_in_shard)?;
    }

    Ok(output)
}

fn read_file_bytes_at(
    storage: &BackupStorage,
    path: &Path,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    storage.read_range(path, offset, len)
}

#[cfg(test)]
mod tests {
    use super::BucketEntryCandidate;
    use super::BucketIndexEntryLayout;
    use super::ChunkRefResolution;
    use super::ContinuationEntryEncoding;
    use super::FileChunkContinuation;
    use super::detect_continuation_entry_encoding as detect_continuation_entry_encoding_with_storage;
    use super::is_supported_file_chunk_kind;
    use super::layout_d_record_trailer_crc32;
    use super::parse_aux_direct_descriptor;
    use super::parse_aux_indirect_descriptor_ref;
    use super::parse_aux_second_level_layout_c;
    use super::parse_aux_second_level_layout_d;
    use super::parse_aux_second_level_layout_e;
    use super::parse_aux_second_level_layout_f;
    use super::parse_direct_descriptor_run_layout;
    use super::parse_file_chunk_continuation;
    use super::parse_prefixed_direct_descriptor_run_layout;
    use super::parse_segmented_aux_direct_descriptor;
    use super::read_continuation_chunk_ref as read_continuation_chunk_ref_with_storage;
    use super::read_continuation_chunk_ref_entry as read_continuation_chunk_ref_entry_with_storage;
    use super::resolve_aux_chunk_ref as resolve_aux_chunk_ref_with_storage;
    use super::resolve_chunk_ref as resolve_chunk_ref_with_storage;
    use crate::hyper::storage::BackupStorage;
    use md5::Digest;
    use md5::Md5;
    use std::path::Path;

    fn storage_for(path: &Path) -> BackupStorage {
        BackupStorage::open(path).expect("storage should open")
    }

    fn resolve_chunk_ref(
        chunk_index_dir: &Path,
        bucket_data_dir: &Path,
        chunk_ref: u64,
    ) -> eyre::Result<ChunkRefResolution> {
        let storage = storage_for(
            chunk_index_dir
                .parent()
                .expect("chunk index dir should have a parent backup root"),
        );
        resolve_chunk_ref_with_storage(&storage, chunk_index_dir, bucket_data_dir, chunk_ref)
    }

    fn resolve_aux_chunk_ref(
        chunk_index_dir: &Path,
        bucket_data_dir: &Path,
        chunk_ref: u64,
    ) -> eyre::Result<ChunkRefResolution> {
        let storage = storage_for(
            chunk_index_dir
                .parent()
                .expect("chunk index dir should have a parent backup root"),
        );
        resolve_aux_chunk_ref_with_storage(&storage, chunk_index_dir, bucket_data_dir, chunk_ref)
    }

    fn read_continuation_chunk_ref(
        index_dir: &Path,
        global_offset: u64,
        encoding: ContinuationEntryEncoding,
    ) -> eyre::Result<u64> {
        let storage = storage_for(index_dir);
        read_continuation_chunk_ref_with_storage(&storage, index_dir, global_offset, encoding)
    }

    fn detect_continuation_entry_encoding(
        index_dir: &Path,
        table_offset: u64,
    ) -> eyre::Result<ContinuationEntryEncoding> {
        let storage = storage_for(index_dir);
        detect_continuation_entry_encoding_with_storage(&storage, index_dir, table_offset)
    }

    fn read_continuation_chunk_ref_entry(
        index_dir: &Path,
        entry_offset: u64,
        encoding: ContinuationEntryEncoding,
    ) -> eyre::Result<super::ContinuationChunkRefRead> {
        let storage = storage_for(index_dir);
        read_continuation_chunk_ref_entry_with_storage(&storage, index_dir, entry_offset, encoding)
    }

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
    fn supports_observed_file_chunk_record_kinds() {
        assert!(is_supported_file_chunk_kind(0x01));
        assert!(is_supported_file_chunk_kind(0x89));
        assert!(is_supported_file_chunk_kind(0x99));
        assert!(!is_supported_file_chunk_kind(0x79));
    }

    #[test]
    fn parses_observed_compact_file_chunk_record_kind() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let mut bytes = vec![
            0x00, 0x00, 0x00, 0x01, 0xA9, 0x3B, 0x02, 0x00, 0x00, 0x00, 0x02, 0x18,
        ];
        let first_ref = 0x0000_0003_1C0E_BCDC_u64;
        for index in 0..67 {
            bytes.extend_from_slice(&(first_ref + index * 29).to_be_bytes());
        }
        std::fs::write(temp_dir.path().join("0.idx"), bytes).expect("shard should write");

        let storage = storage_for(temp_dir.path());
        let record = super::read_file_chunk_record(&storage, temp_dir.path(), 0)
            .expect("compact file chunk record should parse");

        assert_eq!(record.kind, 0x01);
        assert_eq!(record.chunk_index_refs.len(), 67);
        assert_eq!(record.chunk_index_refs[0], 0x0000_0003_1C0E_BCDC);
        assert_eq!(record.chunk_index_refs[1], 0x0000_0003_1C0E_BCF9);
        assert_eq!(record.continuation, None);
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
    fn parses_segmented_aux_direct_descriptor_layout() {
        let raw = [
            0x00, 0x00, 0x00, 0xD8, 0xA4, 0x00, 0x02, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xA7, 0x76, 0x0C,
            0x7A,
        ];
        assert_eq!(
            parse_segmented_aux_direct_descriptor(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 27,
                bucket_id: 164,
                bucket_index_offset: 0x0002_2C00,
                flags: 0x00,
                entry_layout: BucketIndexEntryLayout::Legacy28,
            })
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
        assert_eq!(parse_aux_indirect_descriptor_ref(&raw), Some(0x1_B204_E7F0));
    }

    #[test]
    fn parses_vendor_prepared_v3_citation_without_masking_high_bit() {
        let raw = [
            0x01, 0x00, 0x00, 0x00, 0x00, 0xE4, 0xCC, 0xDC, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x6A, 0x50, 0x03,
            0x23,
        ];
        assert_eq!(parse_aux_indirect_descriptor_ref(&raw), Some(0xE4CC_DC01));
    }

    #[test]
    fn parses_vendor_prepared_v3_direct_record_after_citation() {
        let raw = [
            0x00, 0x00, 0x00, 0x77, 0x01, 0x00, 0x00, 0xAF, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xA9, 0x63, 0xC1,
            0x19,
        ];
        assert_eq!(
            parse_segmented_aux_direct_descriptor(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 14,
                bucket_id: 1793,
                bucket_index_offset: 0x0000_AF60,
                flags: 0x00,
                entry_layout: BucketIndexEntryLayout::Legacy28,
            })
        );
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
            Some(BucketEntryCandidate {
                bucket_segment_id: 1,
                bucket_id: 55,
                bucket_index_offset: 0x0002_3EA0,
                flags: 0x9A,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_vendor_prepared_layout_d_offset() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0xCF, 0x46, 0x7F, 0x23, 0x00, 0x00, 0x00, 0x2C, 0x28, 0x00,
            0x01, 0x02, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_d(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 1,
                bucket_id: 44,
                bucket_index_offset: 0x0002_2BE0,
                flags: 0x28,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_vendor_prepared_layout_d_0x28_descriptor() {
        let second_level = [
            0x00, 0x00, 0x00, 0x01, 0xCF, 0x46, 0x7F, 0x23, 0x00, 0x00, 0x00, 0x2C, 0x28, 0x00,
            0x01, 0x02, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let candidate =
            parse_aux_second_level_layout_d(&second_level).expect("vendor descriptor should parse");
        assert_eq!(candidate.bucket_segment_id, 1);
        assert_eq!(candidate.bucket_id, 44);
        assert_eq!(candidate.bucket_index_offset, 0x0002_2BE0);
        assert_eq!(candidate.flags, 0x28);
    }

    #[test]
    fn resolves_aux_second_level_layout_d_from_nonzero_segment() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        let bucket_segment1_dir = bucket_data_dir.join("1");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket segment 0 should create");
        std::fs::create_dir_all(&bucket_segment1_dir).expect("bucket segment 1 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x01, 0x08, 0xB2, 0x38, 0xEB, 0x00, 0x00, 0x00, 0x14, 0x2A, 0x00,
            0x01, 0xD5, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let wrong_payload = b"seg0";
        let wrong_checksum = Md5::digest(wrong_payload);
        std::fs::write(bucket_segment0_dir.join("20.bucket"), wrong_payload)
            .expect("segment 0 bucket should write");
        let prepared_offset = 0x1D520;
        let mut bucket0_index_bytes = vec![0_u8; prepared_offset + 32];
        bucket0_index_bytes[prepared_offset..prepared_offset + 4]
            .copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[prepared_offset + 4..prepared_offset + 8]
            .copy_from_slice(&0_u32.to_be_bytes());
        bucket0_index_bytes[prepared_offset + 8..prepared_offset + 12]
            .copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[prepared_offset + 12..prepared_offset + 28]
            .copy_from_slice(&wrong_checksum);
        let wrong_trailer = layout_d_record_trailer_crc32(
            &bucket0_index_bytes[prepared_offset..prepared_offset + 28],
        );
        bucket0_index_bytes[prepared_offset + 28..prepared_offset + 32]
            .copy_from_slice(&wrong_trailer.to_be_bytes());
        std::fs::write(bucket_segment0_dir.join("20.index"), bucket0_index_bytes)
            .expect("segment 0 index should write");

        let correct_payload = b"seg1";
        let correct_checksum = Md5::digest(correct_payload);
        std::fs::write(bucket_segment1_dir.join("20.bucket"), correct_payload)
            .expect("segment 1 bucket should write");
        let mut bucket1_index_bytes = vec![0_u8; prepared_offset + 32];
        bucket1_index_bytes[prepared_offset..prepared_offset + 4]
            .copy_from_slice(&4_u32.to_be_bytes());
        bucket1_index_bytes[prepared_offset + 4..prepared_offset + 8]
            .copy_from_slice(&0_u32.to_be_bytes());
        bucket1_index_bytes[prepared_offset + 8..prepared_offset + 12]
            .copy_from_slice(&4_u32.to_be_bytes());
        bucket1_index_bytes[prepared_offset + 12..prepared_offset + 28]
            .copy_from_slice(&correct_checksum);
        let correct_trailer = layout_d_record_trailer_crc32(
            &bucket1_index_bytes[prepared_offset..prepared_offset + 28],
        );
        bucket1_index_bytes[prepared_offset + 28..prepared_offset + 32]
            .copy_from_slice(&correct_trailer.to_be_bytes());
        std::fs::write(bucket_segment1_dir.join("20.index"), bucket1_index_bytes)
            .expect("segment 1 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve from layout_d");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 1);
        assert_eq!(resolved.bucket_id, 20);
        assert_eq!(resolved.flags, 0x2A);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
        assert_eq!(
            resolved.index_entry.checksum,
            <[u8; 16]>::from(correct_checksum)
        );
        assert_eq!(resolved.index_entry.trailer, Some(correct_trailer));
    }

    #[test]
    fn layout_d_live_0x2a_record_trailer_is_crc32_of_first_28_bytes() {
        let record = [
            0x00, 0x00, 0x1C, 0x0C, 0x01, 0xDB, 0x7F, 0xEF, 0x00, 0x00, 0x1C, 0x0C, 0xC6, 0x81,
            0xA4, 0xB4, 0xA0, 0x27, 0xA9, 0x76, 0x8F, 0x18, 0xA3, 0xCA, 0x2D, 0x17, 0x8F, 0xF6,
            0x51, 0x24, 0xB9, 0x1D,
        ];

        assert_eq!(
            layout_d_record_trailer_crc32(&record[..28]),
            u32::from_be_bytes([record[28], record[29], record[30], record[31]])
        );
    }

    #[test]
    fn resolves_aux_second_level_layout_d_live_0x2a_sample_to_current_record_tuple() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment1_dir = bucket_data_dir.join("1");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment1_dir).expect("bucket segment 1 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x01, 0x08, 0xB2, 0x38, 0xEB, 0x00, 0x00, 0x00, 0x14, 0x2A, 0x00,
            0x01, 0xD5, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let live_record = [
            0x00, 0x00, 0x1C, 0x0C, 0x01, 0xDB, 0x7F, 0xEF, 0x00, 0x00, 0x1C, 0x0C, 0xC6, 0x81,
            0xA4, 0xB4, 0xA0, 0x27, 0xA9, 0x76, 0x8F, 0x18, 0xA3, 0xCA, 0x2D, 0x17, 0x8F, 0xF6,
            0x51, 0x24, 0xB9, 0x1D,
        ];
        let mut bucket_index_bytes = vec![0_u8; 0x1D520 + live_record.len()];
        bucket_index_bytes[0x1D520..(0x1D520 + live_record.len())].copy_from_slice(&live_record);
        std::fs::write(bucket_segment1_dir.join("20.index"), bucket_index_bytes)
            .expect("bucket index should write");

        let bucket_len = 0x01DB7FEF_u64 + 0x1C0C_u64;
        let bucket_file = std::fs::File::create(bucket_segment1_dir.join("20.bucket"))
            .expect("bucket file should create");
        bucket_file
            .set_len(bucket_len)
            .expect("bucket file should be extended to fit current tuple");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve from live layout_d 0x2A sample");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };

        assert_eq!(resolved.bucket_segment_id, 1);
        assert_eq!(resolved.bucket_id, 20);
        assert_eq!(resolved.flags, 0x2A);
        assert_eq!(resolved.index_entry.chunk_size, 0x1C0C);
        assert_eq!(resolved.index_entry.bucket_offset, 0x01DB7FEF);
        assert_eq!(resolved.index_entry.original_size, 0x1C0C);
        assert_eq!(resolved.index_entry.trailer, Some(0x5124_B91D));

        // The current Rust parser still resolves the raw record tuple, not the vendor's later
        // prepared-chunk values observed at runtime (`0x1CFA`, `0x01BD6984`).
        assert_ne!(resolved.index_entry.chunk_size, 0x1CFA);
        assert_ne!(resolved.index_entry.bucket_offset, 0x01BD6984);
    }

    #[test]
    fn parses_aux_second_level_layout_d_live_0x6a_sample() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0x5A, 0x37, 0xB6, 0x1C, 0x00, 0x00, 0x00, 0x18, 0x6A, 0x00,
            0x03, 0x01, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_d(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 1,
                bucket_id: 24,
                bucket_index_offset: 0x0003_01E0,
                flags: 0x6A,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn resolves_aux_second_level_layout_d_live_0x6a_sample() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        let bucket_segment1_dir = bucket_data_dir.join("1");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket segment 0 should create");
        std::fs::create_dir_all(&bucket_segment1_dir).expect("bucket segment 1 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x01, 0x5A, 0x37, 0xB6, 0x1C, 0x00, 0x00, 0x00, 0x18, 0x6A, 0x00,
            0x03, 0x01, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let wrong_payload = b"seg0";
        let wrong_checksum = Md5::digest(wrong_payload);
        std::fs::write(bucket_segment0_dir.join("24.bucket"), wrong_payload)
            .expect("segment 0 bucket should write");
        let mut bucket0_index_bytes = vec![0_u8; 0x301E0 + 32];
        bucket0_index_bytes[0x301E0..0x301E4].copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[0x301E4..0x301E8].copy_from_slice(&0_u32.to_be_bytes());
        bucket0_index_bytes[0x301E8..0x301EC].copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[0x301EC..0x301FC].copy_from_slice(&wrong_checksum);
        let wrong_trailer = layout_d_record_trailer_crc32(&bucket0_index_bytes[0x301E0..0x301FC]);
        bucket0_index_bytes[0x301FC..0x30200].copy_from_slice(&wrong_trailer.to_be_bytes());
        std::fs::write(bucket_segment0_dir.join("24.index"), bucket0_index_bytes)
            .expect("segment 0 index should write");

        let correct_payload = b"seg1-layoutd-6a";
        let correct_checksum = Md5::digest(correct_payload);
        std::fs::write(bucket_segment1_dir.join("24.bucket"), correct_payload)
            .expect("segment 1 bucket should write");
        let mut bucket1_index_bytes = vec![0_u8; 0x301E0 + 32];
        bucket1_index_bytes[0x301E0..0x301E4].copy_from_slice(&15_u32.to_be_bytes());
        bucket1_index_bytes[0x301E4..0x301E8].copy_from_slice(&0_u32.to_be_bytes());
        bucket1_index_bytes[0x301E8..0x301EC].copy_from_slice(&15_u32.to_be_bytes());
        bucket1_index_bytes[0x301EC..0x301FC].copy_from_slice(&correct_checksum);
        let correct_trailer = layout_d_record_trailer_crc32(&bucket1_index_bytes[0x301E0..0x301FC]);
        bucket1_index_bytes[0x301FC..0x30200].copy_from_slice(&correct_trailer.to_be_bytes());
        std::fs::write(bucket_segment1_dir.join("24.index"), bucket1_index_bytes)
            .expect("segment 1 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve from layout_d 0x6A sample");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 1);
        assert_eq!(resolved.bucket_id, 24);
        assert_eq!(resolved.flags, 0x6A);
        assert_eq!(resolved.index_entry.chunk_size, 15);
        assert_eq!(resolved.index_entry.original_size, 15);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
        assert_eq!(
            resolved.index_entry.checksum,
            <[u8; 16]>::from(correct_checksum)
        );
        assert_eq!(resolved.index_entry.trailer, Some(correct_trailer));
    }

    #[test]
    fn resolves_aux_second_level_layout_d_when_bucket_index_offset_rolls_into_next_bucket() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment1_dir = bucket_data_dir.join("1");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment1_dir).expect("bucket segment 1 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x01, 0xF1, 0x59, 0x95, 0x26, 0x00, 0x00, 0x00, 0x18, 0xD5, 0x00,
            0x03, 0x1F, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let bucket24_index_bytes = vec![0_u8; 0x31D00];
        std::fs::write(bucket_segment1_dir.join("24.index"), bucket24_index_bytes)
            .expect("bucket 24 index should write");

        let payload = b"layout-d-rollover-payload";
        let checksum = Md5::digest(payload);
        std::fs::write(bucket_segment1_dir.join("25.bucket"), payload)
            .expect("bucket 25 should write");
        let mut bucket25_index_bytes = vec![0_u8; 0x260 + 32];
        bucket25_index_bytes[0x260..0x264]
            .copy_from_slice(&(u32::try_from(payload.len()).expect("len fits u32")).to_be_bytes());
        bucket25_index_bytes[0x264..0x268].copy_from_slice(&0_u32.to_be_bytes());
        bucket25_index_bytes[0x268..0x26C]
            .copy_from_slice(&(u32::try_from(payload.len()).expect("len fits u32")).to_be_bytes());
        bucket25_index_bytes[0x26C..0x27C].copy_from_slice(&checksum);
        let trailer = layout_d_record_trailer_crc32(&bucket25_index_bytes[0x260..0x27C]);
        bucket25_index_bytes[0x27C..0x280].copy_from_slice(&trailer.to_be_bytes());
        std::fs::write(bucket_segment1_dir.join("25.index"), bucket25_index_bytes)
            .expect("bucket 25 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve from rollover layout_d sample");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };

        assert_eq!(resolved.bucket_segment_id, 1);
        assert_eq!(resolved.bucket_id, 25);
        assert_eq!(resolved.flags, 0xD5);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
        assert_eq!(
            resolved.index_entry.chunk_size,
            u32::try_from(payload.len()).expect("len fits u32")
        );
        assert_eq!(
            resolved.index_entry.original_size,
            u32::try_from(payload.len()).expect("len fits u32")
        );
        assert_eq!(resolved.index_entry.checksum, <[u8; 16]>::from(checksum));
        assert_eq!(resolved.index_entry.trailer, Some(trailer));
    }

    #[test]
    fn layout_d_live_0x6a_record_trailer_is_crc32_of_first_28_bytes() {
        let record = [
            0x00, 0x00, 0x22, 0x52, 0x03, 0x04, 0x98, 0x29, 0x00, 0x00, 0x22, 0x52, 0x7E, 0x92,
            0x93, 0x74, 0x82, 0xBD, 0x77, 0xA9, 0x35, 0x83, 0x26, 0x72, 0x99, 0xF5, 0xDF, 0xEF,
            0x1C, 0x8C, 0xF1, 0xE6,
        ];

        assert_eq!(
            layout_d_record_trailer_crc32(&record[..28]),
            u32::from_be_bytes([record[28], record[29], record[30], record[31]])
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
            Some(BucketEntryCandidate {
                bucket_segment_id: 0,
                bucket_id: 3,
                bucket_index_offset: 0x0000_22C0,
                flags: 0x01,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_aux_second_level_layout_e_modern_variant() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0x56, 0x00, 0xAA, 0x4D, 0x01, 0x00, 0x00, 0x00, 0x00, 0x39,
            0x3D, 0xF6, 0x89, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_e(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 1,
                bucket_id: 57,
                bucket_index_offset: 0x0000_F680,
                flags: 0x01,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_aux_second_level_layout_e_modern_variant_cursor_advances_by_32_byte_records() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0x86, 0x60, 0xBC, 0xBA, 0x01, 0x00, 0x00, 0x00, 0x00, 0x39,
            0x3D, 0xF6, 0xA6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_e(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 1,
                bucket_id: 57,
                bucket_index_offset: 0x0000_F6A0,
                flags: 0x01,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_aux_second_level_layout_e_segment_swizzled_variant() {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0xD5, 0xBB, 0x3A, 0xEE, 0x01, 0x00, 0x00, 0x00, 0x00, 0x39,
            0x0F, 0xA4, 0xEF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_e(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 15,
                bucket_id: 57,
                bucket_index_offset: 0x0000_A500,
                flags: 0x01,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn parses_aux_second_level_layout_e_segment_swizzled_variant_cursor_advances_by_32_byte_records()
     {
        let raw = [
            0x00, 0x00, 0x00, 0x01, 0x8D, 0xD3, 0x76, 0xFF, 0x01, 0x00, 0x00, 0x00, 0x00, 0x39,
            0x0F, 0xA5, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_aux_second_level_layout_e(&raw),
            Some(BucketEntryCandidate {
                bucket_segment_id: 15,
                bucket_id: 57,
                bucket_index_offset: 0x0000_A520,
                flags: 0x01,
                entry_layout: BucketIndexEntryLayout::LayoutD32,
            })
        );
    }

    #[test]
    fn resolves_aux_chunk_ref_from_second_level_layout_e_nonzero_segment() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        let bucket_segment21_dir = bucket_data_dir.join("21");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket segment 0 should create");
        std::fs::create_dir_all(&bucket_segment21_dir).expect("bucket segment 21 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xDF, 0xC0,
            0x98, 0x32, 0x00, 0x00, 0x00, 0x15, 0x0B, 0x00, 0x02, 0x91, 0x60, 0x00, 0x00, 0x00,
            0x00,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let wrong_payload = b"seg0";
        let wrong_checksum = Md5::digest(wrong_payload);
        std::fs::write(bucket_segment0_dir.join("11.bucket"), wrong_payload)
            .expect("segment 0 bucket should write");
        let mut bucket0_index_bytes = vec![0_u8; 0x29160 + 32];
        bucket0_index_bytes[0x29160..0x29164].copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[0x29164..0x29168].copy_from_slice(&0_u32.to_be_bytes());
        bucket0_index_bytes[0x29168..0x2916C].copy_from_slice(&4_u32.to_be_bytes());
        bucket0_index_bytes[0x2916C..0x2917C].copy_from_slice(&wrong_checksum);
        bucket0_index_bytes[0x2917C..0x29180].copy_from_slice(&0x1111_2222_u32.to_be_bytes());
        std::fs::write(bucket_segment0_dir.join("11.index"), bucket0_index_bytes)
            .expect("segment 0 index should write");

        let correct_payload = b"seg21";
        let correct_checksum = Md5::digest(correct_payload);
        std::fs::write(bucket_segment21_dir.join("11.bucket"), correct_payload)
            .expect("segment 21 bucket should write");
        let mut bucket21_index_bytes = vec![0_u8; 0x29160 + 32];
        bucket21_index_bytes[0x29160..0x29164].copy_from_slice(&5_u32.to_be_bytes());
        bucket21_index_bytes[0x29164..0x29168].copy_from_slice(&0_u32.to_be_bytes());
        bucket21_index_bytes[0x29168..0x2916C].copy_from_slice(&5_u32.to_be_bytes());
        bucket21_index_bytes[0x2916C..0x2917C].copy_from_slice(&correct_checksum);
        bucket21_index_bytes[0x2917C..0x29180].copy_from_slice(&0x3333_4444_u32.to_be_bytes());
        std::fs::write(bucket_segment21_dir.join("11.index"), bucket21_index_bytes)
            .expect("segment 21 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve from layout_e");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 21);
        assert_eq!(resolved.bucket_id, 11);
        assert_eq!(resolved.flags, 0x01);
        assert_eq!(resolved.index_entry.chunk_size, 5);
        assert_eq!(resolved.index_entry.original_size, 5);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
        assert_eq!(
            resolved.index_entry.checksum,
            <[u8; 16]>::from(correct_checksum)
        );
        assert_eq!(resolved.index_entry.trailer, Some(0x3333_4444));
    }

    #[test]
    fn parses_aux_second_level_layout_f() {
        let raw = [
            0x00, 0x00, 0x00, 0x0C, 0xB5, 0x00, 0x03, 0x1F, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xCB, 0x42, 0x82,
            0x2E,
        ];
        assert_eq!(
            parse_aux_second_level_layout_f(&raw),
            Some((3, 0x0000_1F60, 0xB5))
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
    fn continuation_entry_decodes_u56_with_trailing_zero() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(&shard, [0x00, 0x00, 0x02, 0x5C, 0x36, 0xCF, 0xE2, 0x00])
            .expect("shard should write");

        let value = read_continuation_chunk_ref(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU56WithTrailingZero,
        )
        .expect("u56 continuation should decode");
        assert_eq!(value, 0x0000_025C_36CF_E2);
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
    fn continuation_entry_decodes_tagged_u32_with_trailing_two() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(&shard, [0x5B, 0xC4, 0xE8, 0xF3, 0x00, 0x00, 0x00, 0x02])
            .expect("shard should write");

        let value = read_continuation_chunk_ref(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU32WithTrailingTwo,
        )
        .expect("tagged u32 continuation with trailing two should decode");
        assert_eq!(value, 0x0000_0000_5BC4_E8F3);
    }

    #[test]
    fn detects_tagged_u32_continuation_with_trailing_two() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(
            &shard,
            [
                0x5B, 0xC4, 0xE8, 0xF3, 0x00, 0x00, 0x00, 0x02, 0x5B, 0xC4, 0xE9, 0x10, 0x00, 0x00,
                0x00, 0x02,
            ],
        )
        .expect("shard should write");

        let encoding =
            detect_continuation_entry_encoding(temp_dir.path(), 0).expect("encoding should detect");
        assert_eq!(
            encoding,
            ContinuationEntryEncoding::BigEndianU32WithTrailingTwo
        );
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
    fn u56_entry_can_chain_to_next_continuation() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let shard = temp_dir.path().join("0.idx");
        std::fs::write(
            &shard,
            [
                0x00, 0x00, 0x02, 0x5C, 0x36, 0xCF, 0xE2, 0x74, 0x00, 0x00, 0x00, 0x70, 0xD8, 0xFC,
                0xF2,
            ],
        )
        .expect("shard should write");

        let entry = read_continuation_chunk_ref_entry(
            temp_dir.path(),
            0,
            ContinuationEntryEncoding::BigEndianU56WithTrailingZero,
        )
        .expect("u56 continuation should chain");

        let expected_continuation = FileChunkContinuation {
            table_offset: 0x70D8_FCF2,
            table_prefix_bytes: 0,
        };
        assert_eq!(entry.chunk_ref, 0x0000_025C_36CF_E2);
        assert_eq!(entry.next_entry_offset, 7);
        assert_eq!(entry.next_continuation, Some(expected_continuation));
    }

    #[test]
    fn resolves_aux_chunk_ref_from_first_level_layout_e() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket data dir should create");

        let raw_descriptor = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xAA, 0xBB,
            0xCC, 0xDD, 0x00, 0x00, 0x00, 0x4B, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        std::fs::write(chunk_index_dir.join("0.idx"), raw_descriptor)
            .expect("chunk index shard should write");

        let bucket_bytes = b"test";
        std::fs::write(bucket_segment0_dir.join("3.bucket"), bucket_bytes)
            .expect("bucket data should write");
        let checksum = Md5::digest(bucket_bytes);

        let mut index_entry = Vec::with_capacity(28);
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&0_u32.to_be_bytes());
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&checksum);
        std::fs::write(bucket_segment0_dir.join("3.index"), index_entry)
            .expect("bucket index should write");

        let resolved = resolve_aux_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("aux ref should resolve");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("aux ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 0);
        assert_eq!(resolved.bucket_id, 3);
        assert_eq!(resolved.flags, 0x01);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
    }

    #[test]
    fn resolves_aux_chunk_ref_from_standard_descriptor_layout() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket data dir should create");

        let raw_descriptor = [
            0x00, 0x00, 0x00, 0x4B, 0x91, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];
        std::fs::write(chunk_index_dir.join("0.idx"), raw_descriptor)
            .expect("chunk index shard should write");

        let bucket_bytes = b"test";
        std::fs::write(bucket_segment0_dir.join("75.bucket"), bucket_bytes)
            .expect("bucket data should write");
        let checksum = Md5::digest(bucket_bytes);

        let mut index_entry = Vec::with_capacity(28);
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&0_u32.to_be_bytes());
        index_entry.extend_from_slice(&4_u32.to_be_bytes());
        index_entry.extend_from_slice(&checksum);
        std::fs::write(bucket_segment0_dir.join("75.index"), index_entry)
            .expect("bucket index should write");

        let resolved = resolve_aux_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("aux ref should resolve from standard layout");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("aux ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 0);
        assert_eq!(resolved.bucket_id, 75);
        assert_eq!(resolved.flags, 0x91);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
    }

    #[test]
    fn resolves_segmented_direct_descriptor_before_standard_descriptor() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        let bucket_segment27_dir = bucket_data_dir.join("27");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket segment 0 should create");
        std::fs::create_dir_all(&bucket_segment27_dir).expect("bucket segment 27 should create");

        let direct_descriptor = [
            0x00, 0x00, 0x00, 0xD8, 0xA4, 0x00, 0x02, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xA7, 0x76, 0x0C,
            0x7A,
        ];
        std::fs::write(chunk_index_dir.join("0.idx"), direct_descriptor)
            .expect("chunk index shard should write");

        let wrong_payload = b"bad!";
        let wrong_checksum = Md5::digest(wrong_payload);
        std::fs::write(bucket_segment0_dir.join("216.bucket"), wrong_payload)
            .expect("bucket 216 should write");
        let mut bucket216_index_bytes = vec![0_u8; 0x22C00 + 28];
        bucket216_index_bytes[0x22C00..0x22C04].copy_from_slice(&4_u32.to_be_bytes());
        bucket216_index_bytes[0x22C04..0x22C08].copy_from_slice(&0_u32.to_be_bytes());
        bucket216_index_bytes[0x22C08..0x22C0C].copy_from_slice(&4_u32.to_be_bytes());
        bucket216_index_bytes[0x22C0C..0x22C1C].copy_from_slice(&wrong_checksum);
        std::fs::write(bucket_segment0_dir.join("216.index"), bucket216_index_bytes)
            .expect("bucket 216 index should write");

        let correct_payload = b"good";
        let correct_checksum = Md5::digest(correct_payload);
        std::fs::write(bucket_segment27_dir.join("164.bucket"), correct_payload)
            .expect("bucket 164 should write");
        let mut bucket164_index_bytes = vec![0_u8; 0x22C00 + 28];
        bucket164_index_bytes[0x22C00..0x22C04].copy_from_slice(&4_u32.to_be_bytes());
        bucket164_index_bytes[0x22C04..0x22C08].copy_from_slice(&0_u32.to_be_bytes());
        bucket164_index_bytes[0x22C08..0x22C0C].copy_from_slice(&4_u32.to_be_bytes());
        bucket164_index_bytes[0x22C0C..0x22C1C].copy_from_slice(&correct_checksum);
        std::fs::write(
            bucket_segment27_dir.join("164.index"),
            bucket164_index_bytes,
        )
        .expect("bucket 164 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 27);
        assert_eq!(resolved.bucket_id, 164);
        assert_eq!(resolved.flags, 0x00);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
        assert_eq!(resolved.index_entry.bucket_offset, 0);
    }

    #[test]
    fn resolves_segmented_second_level_descriptor_before_standard_and_layout_f() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        let bucket_segment1_dir = bucket_data_dir.join("1");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket segment 0 should create");
        std::fs::create_dir_all(&bucket_segment1_dir).expect("bucket segment 1 should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x0D, 0x03, 0x00, 0x01, 0xAC, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x25, 0x29, 0xC4,
            0xBA,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let wrong_standard_payload = b"std!";
        let wrong_standard_checksum = Md5::digest(wrong_standard_payload);
        std::fs::write(
            bucket_segment0_dir.join("13.bucket"),
            wrong_standard_payload,
        )
        .expect("bucket 13 should write");
        let mut bucket13_index_bytes = vec![0_u8; 0x1AC20 + 28];
        bucket13_index_bytes[0x1AC20..0x1AC24].copy_from_slice(&4_u32.to_be_bytes());
        bucket13_index_bytes[0x1AC24..0x1AC28].copy_from_slice(&0_u32.to_be_bytes());
        bucket13_index_bytes[0x1AC28..0x1AC2C].copy_from_slice(&4_u32.to_be_bytes());
        bucket13_index_bytes[0x1AC2C..0x1AC3C].copy_from_slice(&wrong_standard_checksum);
        std::fs::write(bucket_segment0_dir.join("13.index"), bucket13_index_bytes)
            .expect("bucket 13 index should write");

        let wrong_layout_f_payload = b"lay!";
        let wrong_layout_f_checksum = Md5::digest(wrong_layout_f_payload);
        std::fs::write(bucket_segment0_dir.join("1.bucket"), wrong_layout_f_payload)
            .expect("bucket 1 should write");
        let mut bucket1_index_bytes = vec![0_u8; 0xAC20 + 28];
        bucket1_index_bytes[0xAC20..0xAC24].copy_from_slice(&4_u32.to_be_bytes());
        bucket1_index_bytes[0xAC24..0xAC28].copy_from_slice(&0_u32.to_be_bytes());
        bucket1_index_bytes[0xAC28..0xAC2C].copy_from_slice(&4_u32.to_be_bytes());
        bucket1_index_bytes[0xAC2C..0xAC3C].copy_from_slice(&wrong_layout_f_checksum);
        std::fs::write(bucket_segment0_dir.join("1.index"), bucket1_index_bytes)
            .expect("bucket 1 index should write");

        let correct_payload = b"good";
        let correct_checksum = Md5::digest(correct_payload);
        std::fs::write(bucket_segment1_dir.join("1283.bucket"), correct_payload)
            .expect("bucket 1283 should write");
        let mut bucket1283_index_bytes = vec![0_u8; 0x1AC20 + 28];
        bucket1283_index_bytes[0x1AC20..0x1AC24].copy_from_slice(&4_u32.to_be_bytes());
        bucket1283_index_bytes[0x1AC24..0x1AC28].copy_from_slice(&0_u32.to_be_bytes());
        bucket1283_index_bytes[0x1AC28..0x1AC2C].copy_from_slice(&4_u32.to_be_bytes());
        bucket1283_index_bytes[0x1AC2C..0x1AC3C].copy_from_slice(&correct_checksum);
        std::fs::write(
            bucket_segment1_dir.join("1283.index"),
            bucket1283_index_bytes,
        )
        .expect("bucket 1283 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve");
        let ChunkRefResolution::Data(resolved) = resolved else {
            panic!("chunk ref should produce data");
        };
        assert_eq!(resolved.bucket_segment_id, 1);
        assert_eq!(resolved.bucket_id, 1283);
        assert_eq!(resolved.flags, 0x00);
        assert_eq!(resolved.index_entry.chunk_size, 4);
        assert_eq!(resolved.index_entry.original_size, 4);
    }

    #[test]
    fn second_level_layout_f_can_mark_non_payload_entries_to_skip() {
        let temp_dir = tempfile::tempdir().expect("temp dir should create");
        let chunk_index_dir = temp_dir.path().join("chunk_index");
        let bucket_data_dir = temp_dir.path().join("bucket_data");
        let bucket_segment0_dir = bucket_data_dir.join("0");
        std::fs::create_dir_all(&chunk_index_dir).expect("chunk_index dir should create");
        std::fs::create_dir_all(&bucket_segment0_dir).expect("bucket data dir should create");

        let mut first_level = [0_u8; 29];
        first_level[0] = 0x01;
        first_level[5..9].copy_from_slice(&64_u32.to_be_bytes());
        let second_level = [
            0x00, 0x00, 0x00, 0x0B, 0xA5, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x37, 0x8D, 0x20,
            0xE5,
        ];
        let mut chunk_index_bytes = vec![0_u8; 64 + second_level.len()];
        chunk_index_bytes[..first_level.len()].copy_from_slice(&first_level);
        chunk_index_bytes[64..(64 + second_level.len())].copy_from_slice(&second_level);
        std::fs::write(chunk_index_dir.join("0.idx"), chunk_index_bytes)
            .expect("chunk index shard should write");

        let bucket2_index_entry = [
            0x70, 0x53, 0xA8, 0x6E, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x90, 0x00,
        ];
        std::fs::write(bucket_segment0_dir.join("2.index"), bucket2_index_entry)
            .expect("bucket 2 index should write");
        std::fs::write(bucket_segment0_dir.join("2.bucket"), [0_u8; 8])
            .expect("bucket 2 bucket should write");

        let transformed_bytes = vec![0_u8; 16];
        std::fs::write(bucket_segment0_dir.join("229.bucket"), &transformed_bytes)
            .expect("bucket 229 should write");
        let mut bucket229_index_bytes = vec![0_u8; 0x0BA5 + 28];
        bucket229_index_bytes[0x0BA5..0x0BA9].copy_from_slice(&16_u32.to_be_bytes());
        bucket229_index_bytes[0x0BA9..0x0BAD].copy_from_slice(&0_u32.to_be_bytes());
        bucket229_index_bytes[0x0BAD..0x0BB1].copy_from_slice(&32_u32.to_be_bytes());
        bucket229_index_bytes[0x0BB1..0x0BC1].copy_from_slice(&[0_u8; 16]);
        std::fs::write(bucket_segment0_dir.join("229.index"), bucket229_index_bytes)
            .expect("bucket 229 index should write");

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, 0)
            .expect("chunk ref should resolve as marker");
        assert_eq!(resolved, ChunkRefResolution::Skip);
    }
}
