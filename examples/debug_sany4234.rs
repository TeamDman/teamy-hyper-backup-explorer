use brotli_decompressor::Decompressor;
use eyre::Result;
use lz4_flex::block::decompress;
use lz4_flex::block::decompress_size_prepended;
use md5::Digest;
use md5::Md5;
use snap::raw::Decoder as SnappyDecoder;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use teamy_hyper_backup_explorer::hyper::archive::BackupArchive;
use teamy_hyper_backup_explorer::hyper::index::ChunkRefResolution;
use teamy_hyper_backup_explorer::hyper::index::explain_chunk_ref_resolution;
use teamy_hyper_backup_explorer::hyper::index::read_bucket_chunk_bytes;
use teamy_hyper_backup_explorer::hyper::index::read_file_chunk_record;
use teamy_hyper_backup_explorer::hyper::index::read_virtual_file_record;
use teamy_hyper_backup_explorer::hyper::index::resolve_aux_chunk_ref;
use teamy_hyper_backup_explorer::hyper::index::resolve_chunk_ref;
use teamy_hyper_backup_explorer::hyper::sqlite::CandidateChunkManifest;
use teamy_hyper_backup_explorer::hyper::sqlite::load_candidate_chunk_manifest;
use teamy_hyper_backup_explorer::hyper::storage::BackupStorage;
use teamy_hyper_backup_explorer::hyper::vfs::VirtualPath;

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn find_signature_offset(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_chunk_descriptor_bytes(
    chunk_index_dir: &std::path::Path,
    global_offset: u64,
) -> Result<Vec<u8>> {
    const SHARD_SIZE_BYTES: u64 = 8 * 1024 * 1024;
    let shard = global_offset / SHARD_SIZE_BYTES;
    let local = global_offset % SHARD_SIZE_BYTES;
    let path = chunk_index_dir.join(format!("{shard}.idx"));
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(local))?;
    let mut bytes = vec![0_u8; 29];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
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

fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg() & 0x82F6_3B78;
            crc = (crc >> 1) ^ mask;
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a = 1_u32;
    let mut b = 0_u32;
    for byte in bytes {
        a = (a + u32::from(*byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

fn read_bucket_index_extra_u32(
    backup_root: &std::path::Path,
    segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
) -> Result<Option<u32>> {
    let path = backup_root
        .join("Pool")
        .join("0")
        .join(segment_id.to_string())
        .join(format!("{bucket_id}.index"));
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(u64::from(bucket_index_offset) + 28))?;
    let mut extra = [0_u8; 4];
    if file.read_exact(&mut extra).is_ok() {
        return Ok(Some(u32::from_be_bytes(extra)));
    }
    Ok(None)
}

fn read_bucket_index_record_bytes(
    backup_root: &std::path::Path,
    segment_id: u32,
    bucket_id: u32,
    bucket_index_offset: u32,
    len: usize,
) -> Result<Vec<u8>> {
    let path = backup_root
        .join("Pool")
        .join("0")
        .join(segment_id.to_string())
        .join(format!("{bucket_id}.index"));
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(u64::from(bucket_index_offset)))?;
    let mut bytes = vec![0_u8; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_bucket_window_bytes(
    backup_root: &std::path::Path,
    segment_id: u32,
    bucket_id: u32,
    bucket_offset: u32,
    len: usize,
) -> Result<Vec<u8>> {
    let path = backup_root
        .join("Pool")
        .join("0")
        .join(segment_id.to_string())
        .join(format!("{bucket_id}.bucket"));
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(u64::from(bucket_offset)))?;
    let mut bytes = vec![0_u8; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

const INDEX_RECORD_SIZE: usize = 32;

fn collect_index_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();

    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "index")
            {
                files.push(path);
            }
        }
    }

    files.sort();
    Ok(files)
}

fn aligned_record_md5_offsets(bytes: &[u8], expected_md5: &[u8; 16]) -> Vec<usize> {
    let mut hits = Vec::new();
    for record_offset in (0..bytes.len()).step_by(INDEX_RECORD_SIZE) {
        if record_md5_at(bytes, record_offset) == Some(expected_md5.as_slice()) {
            hits.push(record_offset);
        }
    }
    hits
}

fn record_md5_at(bytes: &[u8], record_offset: usize) -> Option<&[u8]> {
    bytes.get(record_offset + 12..record_offset + 28)
}

fn record_size_at(bytes: &[u8], record_offset: usize) -> Option<u32> {
    bytes
        .get(record_offset..record_offset + 4)
        .map(|size| u32::from_be_bytes(size.try_into().expect("4-byte slice")))
}

fn record_original_size_at(bytes: &[u8], record_offset: usize) -> Option<u32> {
    bytes
        .get(record_offset + 8..record_offset + 12)
        .map(|size| u32::from_be_bytes(size.try_into().expect("4-byte slice")))
}

fn find_adjacent_candidate_pair_offsets(
    bytes: &[u8],
    current_size: u32,
    current_md5: &[u8; 16],
    next_size: u32,
    next_md5: &[u8; 16],
) -> Vec<usize> {
    if bytes.len() < INDEX_RECORD_SIZE * 2 {
        return Vec::new();
    }

    let mut hits = Vec::new();
    for record_offset in (0..=bytes.len() - (INDEX_RECORD_SIZE * 2)).step_by(INDEX_RECORD_SIZE) {
        let next_offset = record_offset + INDEX_RECORD_SIZE;
        let current_matches = record_size_at(bytes, record_offset) == Some(current_size)
            && record_original_size_at(bytes, record_offset) == Some(current_size)
            && record_md5_at(bytes, record_offset) == Some(current_md5.as_slice());
        if !current_matches {
            continue;
        }

        let next_matches = record_size_at(bytes, next_offset) == Some(next_size)
            && record_original_size_at(bytes, next_offset) == Some(next_size)
            && record_md5_at(bytes, next_offset) == Some(next_md5.as_slice());
        if next_matches {
            hits.push(record_offset);
        }
    }

    hits
}

fn print_hit_summary(label: &str, pool_root: &Path, hits: &[(PathBuf, Vec<usize>)]) {
    let total_hits: usize = hits.iter().map(|(_, offsets)| offsets.len()).sum();
    println!(
        "index_scan {label}: total_hits={total_hits} files={} ",
        hits.len()
    );
    for (path, offsets) in hits.iter().take(8) {
        let relative = path.strip_prefix(pool_root).unwrap_or(path);
        println!(
            "    {} :: count={} offsets={}",
            relative.display(),
            offsets.len(),
            offsets
                .iter()
                .take(8)
                .map(|offset| format!("0x{offset:X}"))
                .collect::<Vec<_>>()
                .join(",")
        );
    }
}

fn scan_candidate_index_uniqueness(
    backup_root: &Path,
    manifest: &CandidateChunkManifest,
) -> Result<()> {
    let Some(next_record) = manifest.records.get(1) else {
        println!("index_scan skipped: need at least two candidate records");
        return Ok(());
    };
    let current_record = &manifest.records[0];
    let pool_root = backup_root.join("Pool").join("0");
    let index_files = collect_index_files(&pool_root)?;
    let mut rec0_md5_hits = Vec::new();
    let mut rec1_md5_hits = Vec::new();
    let mut adjacent_pair_hits = Vec::new();

    for path in index_files {
        let bytes = std::fs::read(&path)?;

        let rec0_offsets = aligned_record_md5_offsets(&bytes, &current_record.md5);
        if !rec0_offsets.is_empty() {
            rec0_md5_hits.push((path.clone(), rec0_offsets));
        }

        let rec1_offsets = aligned_record_md5_offsets(&bytes, &next_record.md5);
        if !rec1_offsets.is_empty() {
            rec1_md5_hits.push((path.clone(), rec1_offsets));
        }

        let pair_offsets = find_adjacent_candidate_pair_offsets(
            &bytes,
            current_record.logical_size,
            &current_record.md5,
            next_record.logical_size,
            &next_record.md5,
        );
        if !pair_offsets.is_empty() {
            adjacent_pair_hits.push((path, pair_offsets));
        }
    }

    print_hit_summary("rec0_md5", &pool_root, &rec0_md5_hits);
    print_hit_summary("rec1_md5", &pool_root, &rec1_md5_hits);
    print_hit_summary("rec0_rec1_adjacent_pair", &pool_root, &adjacent_pair_hits);
    Ok(())
}

fn parse_layout_d_index_offset(second_level: &[u8]) -> Option<u32> {
    (second_level.len() >= 17).then(|| {
        u32::from_be_bytes([
            second_level[13],
            second_level[14],
            second_level[15],
            second_level[16],
        ])
    })
}

fn probe_lz4_decode_variant(
    label: &str,
    remapped: &[u8],
    logical_size: u32,
    expected_md5: &[u8; 16],
) {
    for skip in 0..=32.min(remapped.len()) {
        let candidate = &remapped[skip..];
        if let Ok(decoded) = decompress(
            candidate,
            usize::try_from(logical_size).expect("logical size fits usize"),
        ) {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            let head_len = 16.min(decoded.len());
            println!(
                "    remap_probe raw_block label={label} skip={skip} decoded_len={} md5_match={} head={}",
                decoded.len(),
                md5 == *expected_md5,
                hex_bytes(&decoded[..head_len]),
            );
        }

        let mut size_prefixed = Vec::with_capacity(4 + candidate.len());
        size_prefixed.extend_from_slice(&logical_size.to_le_bytes());
        size_prefixed.extend_from_slice(candidate);
        if let Ok(decoded) = decompress_size_prepended(&size_prefixed) {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            let head_len = 16.min(decoded.len());
            println!(
                "    remap_probe size_prefixed label={label} skip={skip} decoded_len={} md5_match={} head={}",
                decoded.len(),
                md5 == *expected_md5,
                hex_bytes(&decoded[..head_len]),
            );
        }

        let mut snappy = SnappyDecoder::new();
        if let Ok(decoded) = snappy.decompress_vec(candidate) {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            let head_len = 16.min(decoded.len());
            println!(
                "    remap_probe snappy_raw label={label} skip={skip} decoded_len={} md5_match={} head={}",
                decoded.len(),
                md5 == *expected_md5,
                hex_bytes(&decoded[..head_len]),
            );
        }

        let mut brotli_reader = Decompressor::new(candidate, 4096);
        let mut decoded = Vec::new();
        if brotli_reader.read_to_end(&mut decoded).is_ok() {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            let head_len = 16.min(decoded.len());
            println!(
                "    remap_probe brotli_raw label={label} skip={skip} decoded_len={} md5_match={} head={}",
                decoded.len(),
                md5 == *expected_md5,
                hex_bytes(&decoded[..head_len]),
            );
        }
    }
}

fn probe_lz4_remaps(raw_chunk: &[u8], logical_size: u32, expected_md5: &[u8; 16]) {
    probe_lz4_decode_variant("identity", raw_chunk, logical_size, expected_md5);
    probe_lz4_decode_variant(
        "not",
        &raw_chunk.iter().map(|byte| !byte).collect::<Vec<_>>(),
        logical_size,
        expected_md5,
    );

    for key in 0_u8..=255 {
        let remapped = raw_chunk.iter().map(|byte| byte ^ key).collect::<Vec<_>>();
        probe_lz4_decode_variant(
            &format!("xor_{key:02X}"),
            &remapped,
            logical_size,
            expected_md5,
        );
    }

    for key in 0_u8..=255 {
        let remapped = raw_chunk
            .iter()
            .map(|byte| byte.wrapping_sub(key))
            .collect::<Vec<_>>();
        probe_lz4_decode_variant(
            &format!("sub_{key:02X}"),
            &remapped,
            logical_size,
            expected_md5,
        );
    }

    for key in 0_u8..=255 {
        let remapped = raw_chunk
            .iter()
            .map(|byte| byte.wrapping_add(key))
            .collect::<Vec<_>>();
        probe_lz4_decode_variant(
            &format!("add_{key:02X}"),
            &remapped,
            logical_size,
            expected_md5,
        );
    }

    let mut cumulative_raw = Vec::with_capacity(raw_chunk.len());
    let mut acc = 0_u8;
    for byte in raw_chunk {
        acc = acc.wrapping_add(*byte);
        cumulative_raw.push(acc);
    }
    probe_lz4_decode_variant(
        "cumulative_raw",
        &cumulative_raw,
        logical_size,
        expected_md5,
    );

    let mut cumulative_sub80 = Vec::with_capacity(raw_chunk.len());
    let mut acc = 0_u8;
    for byte in raw_chunk {
        acc = acc.wrapping_add(byte.wrapping_sub(0x80));
        cumulative_sub80.push(acc);
    }
    probe_lz4_decode_variant(
        "cumulative_sub80",
        &cumulative_sub80,
        logical_size,
        expected_md5,
    );

    let mut cumulative_xor80 = Vec::with_capacity(raw_chunk.len());
    let mut acc = 0_u8;
    for byte in raw_chunk {
        acc = acc.wrapping_add(*byte ^ 0x80);
        cumulative_xor80.push(acc);
    }
    probe_lz4_decode_variant(
        "cumulative_xor80",
        &cumulative_xor80,
        logical_size,
        expected_md5,
    );
}

fn probe_extended_lz4_suffixes(
    label: &str,
    extended: &[u8],
    logical_size: u32,
    expected_md5: &[u8; 16],
) {
    let mut found = false;
    for skip in 0..=32.min(extended.len()) {
        let candidate = &extended[skip..];
        if let Ok(decoded) = decompress(
            candidate,
            usize::try_from(logical_size).expect("logical size fits usize"),
        ) {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            if &md5 == expected_md5 {
                println!(
                    "    extended_probe raw_block label={label} skip={skip} decoded_len={} md5_match=true head={}",
                    decoded.len(),
                    hex_bytes(&decoded[..16.min(decoded.len())]),
                );
                found = true;
            }
        }

        let mut size_prefixed = Vec::with_capacity(4 + candidate.len());
        size_prefixed.extend_from_slice(&logical_size.to_le_bytes());
        size_prefixed.extend_from_slice(candidate);
        if let Ok(decoded) = decompress_size_prepended(&size_prefixed) {
            let md5: [u8; 16] = Md5::digest(&decoded).into();
            if &md5 == expected_md5 {
                println!(
                    "    extended_probe prepended label={label} skip={skip} decoded_len={} md5_match=true head={}",
                    decoded.len(),
                    hex_bytes(&decoded[..16.min(decoded.len())]),
                );
                found = true;
            }
        }
    }

    if !found {
        println!("    extended_probe label={label} no_md5_match");
    }
}

fn probe_trailer_seeded_remaps(
    raw_chunk: &[u8],
    logical_size: u32,
    expected_md5: &[u8; 16],
    trailer: u32,
) {
    let seed = trailer.to_be_bytes();

    let xor_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| *byte ^ seed[index % seed.len()])
        .collect::<Vec<_>>();
    probe_lz4_decode_variant("trailer_xor_be", &xor_seed, logical_size, expected_md5);

    let add_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| byte.wrapping_add(seed[index % seed.len()]))
        .collect::<Vec<_>>();
    probe_lz4_decode_variant("trailer_add_be", &add_seed, logical_size, expected_md5);

    let sub_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| byte.wrapping_sub(seed[index % seed.len()]))
        .collect::<Vec<_>>();
    probe_lz4_decode_variant("trailer_sub_be", &sub_seed, logical_size, expected_md5);

    let seed_le = trailer.to_le_bytes();
    let xor_seed_le = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| *byte ^ seed_le[index % seed_le.len()])
        .collect::<Vec<_>>();
    probe_lz4_decode_variant("trailer_xor_le", &xor_seed_le, logical_size, expected_md5);
}

fn probe_repeating_seed_remaps(
    label_prefix: &str,
    raw_chunk: &[u8],
    logical_size: u32,
    expected_md5: &[u8; 16],
    seed: &[u8],
) {
    if seed.is_empty() {
        return;
    }

    let xor_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| *byte ^ seed[index % seed.len()])
        .collect::<Vec<_>>();
    probe_lz4_decode_variant(
        &format!("{label_prefix}_xor"),
        &xor_seed,
        logical_size,
        expected_md5,
    );

    let add_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| byte.wrapping_add(seed[index % seed.len()]))
        .collect::<Vec<_>>();
    probe_lz4_decode_variant(
        &format!("{label_prefix}_add"),
        &add_seed,
        logical_size,
        expected_md5,
    );

    let sub_seed = raw_chunk
        .iter()
        .enumerate()
        .map(|(index, byte)| byte.wrapping_sub(seed[index % seed.len()]))
        .collect::<Vec<_>>();
    probe_lz4_decode_variant(
        &format!("{label_prefix}_sub"),
        &sub_seed,
        logical_size,
        expected_md5,
    );
}

fn render_resolution(
    label: &str,
    resolution: Result<ChunkRefResolution>,
    storage: &BackupStorage,
    bucket_data_dir: &std::path::Path,
) -> Result<String> {
    match resolution? {
        ChunkRefResolution::Skip => Ok(format!("{label}=SKIP")),
        ChunkRefResolution::Data(resolved) => {
            let bytes = read_bucket_chunk_bytes(
                storage,
                bucket_data_dir,
                resolved.bucket_segment_id,
                resolved.bucket_id,
                resolved.index_entry.bucket_offset,
                resolved.index_entry.chunk_size,
            )?;
            let head_len = 16.min(bytes.len());
            Ok(format!(
                "{label}=bucket={}/{} off=0x{:X} chunk_size={} original_size={} {} head={}",
                resolved.bucket_segment_id,
                resolved.bucket_id,
                resolved.index_entry.bucket_offset,
                resolved.index_entry.chunk_size,
                resolved.index_entry.original_size,
                format_chunk_metadata(&resolved),
                hex_bytes(&bytes[..head_len]),
            ))
        }
    }
}

fn format_chunk_metadata(
    resolved: &teamy_hyper_backup_explorer::hyper::index::ResolvedChunkRef,
) -> String {
    let mut parts = vec![format!("flags=0x{:02X}", resolved.flags)];

    if let Some(version_id) = resolved.version_id {
        parts.push(format!("version_id={version_id}"));
    }

    if let Some(compression_type) = resolved.compression_type {
        parts.push(format!("compression_type={compression_type}"));
    }

    parts.join(" ")
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let source_arg = args
        .next()
        .unwrap_or_else(|| "/photo/pool-beaverCres-20191227/SANY4234.JPG".to_string());
    let remaining_args = args.collect::<Vec<_>>();
    let compare_path = remaining_args
        .iter()
        .find(|arg| arg.as_str() != "--scan-index-uniqueness")
        .cloned();
    let scan_index_uniqueness = remaining_args
        .iter()
        .any(|arg| arg == "--scan-index-uniqueness");

    let archive = BackupArchive::open(r"J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi")?;
    let source = VirtualPath::default().resolve(&source_arg)?;
    let entry = archive.resolve_entry(&source)?;
    let off_virtual_file = entry.off_virtual_file.expect("file pointer");
    let backup_root = archive.backup_root();
    let storage = BackupStorage::open(backup_root)?;
    let virtual_file_index_dir = backup_root.join("Config").join("virtual_file.index");
    let chunk_index_dir = backup_root.join("Pool").join("chunk_index");
    let bucket_data_dir = backup_root.join("Pool").join("0");
    let virtual_record =
        read_virtual_file_record(&storage, &virtual_file_index_dir, off_virtual_file)?;
    let file_chunk_index_dir = backup_root.join("Config").join(format!(
        "file_chunk{}.index",
        virtual_record.file_chunk_index_id
    ));
    let file_chunk_record = read_file_chunk_record(
        &storage,
        &file_chunk_index_dir,
        u64::from(virtual_record.file_chunk_offset),
    )?;
    let candidate_chunk_db_path = {
        let duplicate_path = archive
            .backup_root()
            .join("Config")
            .join("candidate_chunk.db_dup");
        if storage
            .try_metadata(&duplicate_path)?
            .is_some_and(|metadata| metadata.is_file())
        {
            duplicate_path
        } else {
            archive
                .backup_root()
                .join("Config")
                .join("candidate_chunk.db")
        }
    };
    let candidate_manifest = entry
        .name_id()
        .map(|name_id| load_candidate_chunk_manifest(&storage, &candidate_chunk_db_path, name_id))
        .transpose()?
        .flatten();
    let compare_head = compare_path
        .as_deref()
        .map(std::fs::read)
        .transpose()?
        .map(|bytes| bytes[..64.min(bytes.len())].to_vec());

    println!(
        "source={} off_virtual_file={off_virtual_file} file_chunk_id={} file_chunk_offset=0x{:X} refs={}",
        source.render(),
        virtual_record.file_chunk_index_id,
        virtual_record.file_chunk_offset,
        file_chunk_record.chunk_index_refs.len()
    );
    if let Some(manifest) = &candidate_manifest {
        println!(
            "candidate_manifest=cand_id={} records={} total_logical_size={}",
            manifest.cand_id,
            manifest.records.len(),
            manifest.total_logical_size()
        );
        for (index, record) in manifest.records.iter().take(8).enumerate() {
            println!(
                "    candidate[{index}]: chunk_ref={} flags=0x{:X} logical_size={} next_logical_size={} crc32=0x{:08X} md5={}",
                record.chunk_ref,
                record.flags,
                record.logical_size,
                record.next_logical_size,
                record.crc32,
                hex_bytes(&record.md5),
            );
        }
    } else {
        println!("candidate_manifest=NONE");
    }

    if scan_index_uniqueness {
        if let Some(manifest) = &candidate_manifest {
            scan_candidate_index_uniqueness(archive.backup_root(), manifest)?;
        } else {
            println!("index_scan skipped: no candidate manifest");
        }
    }

    for (index, chunk_ref) in file_chunk_record
        .chunk_index_refs
        .iter()
        .take(8)
        .enumerate()
    {
        println!("    file_chunk_ref[{index}]={chunk_ref}");
    }

    let mut combined_raw = Vec::new();

    for (index, chunk_ref) in file_chunk_record
        .chunk_index_refs
        .iter()
        .copied()
        .enumerate()
    {
        let mut layout_d_index_offset = None;
        if index < 3 {
            let explanation = explain_chunk_ref_resolution(
                &storage,
                &chunk_index_dir,
                &bucket_data_dir,
                chunk_ref,
            )?;
            if explanation.contains("layout_d") {
                let first_level_raw = read_chunk_descriptor_bytes(&chunk_index_dir, chunk_ref)?;
                let second_level_ref = u32::from_be_bytes([
                    first_level_raw[5],
                    first_level_raw[6],
                    first_level_raw[7],
                    first_level_raw[8],
                ]) & 0x7FFF_FFFF;
                let second_level_raw =
                    read_chunk_descriptor_bytes(&chunk_index_dir, u64::from(second_level_ref))?;
                layout_d_index_offset = parse_layout_d_index_offset(&second_level_raw);
            }
            let direct = render_resolution(
                "direct",
                resolve_chunk_ref(&storage, &chunk_index_dir, &bucket_data_dir, chunk_ref),
                &storage,
                &bucket_data_dir,
            )?;
            let aux = render_resolution(
                "aux",
                resolve_aux_chunk_ref(&storage, &chunk_index_dir, &bucket_data_dir, chunk_ref),
                &storage,
                &bucket_data_dir,
            )?;
            println!("    probe: {explanation}");
            println!("    probe: {direct}");
            println!("    probe: {aux}");
        }

        let resolved = resolve_chunk_ref(&storage, &chunk_index_dir, &bucket_data_dir, chunk_ref)?;
        match resolved {
            ChunkRefResolution::Skip => {
                println!("{index}: SKIP ref={chunk_ref}");
            }
            ChunkRefResolution::Data(resolved) => {
                let bytes = read_bucket_chunk_bytes(
                    &storage,
                    &bucket_data_dir,
                    resolved.bucket_segment_id,
                    resolved.bucket_id,
                    resolved.index_entry.bucket_offset,
                    resolved.index_entry.chunk_size,
                )?;
                let head_len = 64.min(bytes.len());
                let matches_compare_head = compare_head
                    .as_ref()
                    .is_some_and(|compare| bytes[..head_len] == compare[..head_len]);
                println!(
                    "{index}: ref={chunk_ref} bucket={}/{} bucket_off=0x{:X} chunk_size={} original_size={} {} match_compare_head={matches_compare_head}",
                    resolved.bucket_segment_id,
                    resolved.bucket_id,
                    resolved.index_entry.bucket_offset,
                    resolved.index_entry.chunk_size,
                    resolved.index_entry.original_size,
                    format_chunk_metadata(&resolved),
                );
                println!("    head={}", hex_bytes(&bytes[..head_len]));
                if compare_head.is_some()
                    && index == 0
                    && resolved.flags != 0
                    && let Some(record) = candidate_manifest
                        .as_ref()
                        .and_then(|manifest| manifest.records.first())
                {
                    probe_lz4_remaps(&bytes, record.logical_size, &record.md5);
                    probe_repeating_seed_remaps(
                        "stored_md5",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &resolved.index_entry.checksum,
                    );
                    probe_repeating_seed_remaps(
                        "candidate_md5",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &record.md5,
                    );
                    let trailer_seed = resolved.index_entry.trailer.or_else(|| {
                        layout_d_index_offset
                            .map(|bucket_index_offset| {
                                read_bucket_index_extra_u32(
                                    archive.backup_root(),
                                    resolved.bucket_segment_id,
                                    resolved.bucket_id,
                                    bucket_index_offset,
                                )
                            })
                            .transpose()
                            .ok()
                            .flatten()
                            .flatten()
                    });
                    if let Some(trailer) = trailer_seed {
                        probe_trailer_seeded_remaps(
                            &bytes,
                            record.logical_size,
                            &record.md5,
                            trailer,
                        );
                    }
                }
                if compare_head.is_none()
                    && index == 0
                    && resolved.flags != 0
                    && let Some(record) = candidate_manifest
                        .as_ref()
                        .and_then(|manifest| manifest.records.first())
                {
                    if resolved.flags == 0x2A {
                        let vendor_prepared = read_bucket_window_bytes(
                            archive.backup_root(),
                            resolved.bucket_segment_id,
                            resolved.bucket_id,
                            0x01BD_6984,
                            0x1CFA,
                        )?;
                        let vendor_prepared_head_len = 32.min(vendor_prepared.len());
                        println!(
                            "    vendor_prepared_probe off=0x1BD6984 len=0x1CFA head={}",
                            hex_bytes(&vendor_prepared[..vendor_prepared_head_len]),
                        );
                        if let Ok(decoded) = decompress(
                            &vendor_prepared,
                            usize::try_from(record.logical_size).expect("logical size fits usize"),
                        ) {
                            let decoded_md5: [u8; 16] = Md5::digest(&decoded).into();
                            println!(
                                "    vendor_prepared_probe raw_lz4 decoded_len={} md5_match={} head={}",
                                decoded.len(),
                                decoded_md5 == record.md5,
                                hex_bytes(&decoded[..16.min(decoded.len())]),
                            );
                        }

                        let mut vendor_prepared_size_prefixed =
                            Vec::with_capacity(4 + vendor_prepared.len());
                        vendor_prepared_size_prefixed
                            .extend_from_slice(&record.logical_size.to_le_bytes());
                        vendor_prepared_size_prefixed.extend_from_slice(&vendor_prepared);
                        if let Ok(decoded) =
                            decompress_size_prepended(&vendor_prepared_size_prefixed)
                        {
                            let decoded_md5: [u8; 16] = Md5::digest(&decoded).into();
                            println!(
                                "    vendor_prepared_probe size_prefixed_lz4 decoded_len={} md5_match={} head={}",
                                decoded.len(),
                                decoded_md5 == record.md5,
                                hex_bytes(&decoded[..16.min(decoded.len())]),
                            );
                        }

                        let vendor_adjacent_prepared = read_bucket_window_bytes(
                            archive.backup_root(),
                            12,
                            1112,
                            0x01BD_6984,
                            usize::try_from(record.next_logical_size)
                                .expect("next logical size fits usize"),
                        )?;
                        println!(
                            "    vendor_adjacent_probe bucket=12/1112 off=0x1BD6984 len={} md5={}",
                            vendor_adjacent_prepared.len(),
                            hex_bytes(Md5::digest(&vendor_adjacent_prepared).as_slice()),
                        );
                        let vendor_logical_stream_base = 0x01BD_6984_u32
                            .checked_sub(record.logical_size)
                            .expect("prepared offset should exceed current logical size");
                        let vendor_logical_current = read_bucket_window_bytes(
                            archive.backup_root(),
                            12,
                            1112,
                            vendor_logical_stream_base,
                            usize::try_from(record.logical_size).expect("logical size fits usize"),
                        )?;
                        let vendor_logical_current_md5: [u8; 16] =
                            Md5::digest(&vendor_logical_current).into();
                        println!(
                            "    vendor_logical_probe bucket=12/1112 off=0x{vendor_logical_stream_base:08X} len={} md5_match={} md5={} head={}",
                            vendor_logical_current.len(),
                            vendor_logical_current_md5 == record.md5,
                            hex_bytes(&vendor_logical_current_md5),
                            hex_bytes(
                                &vendor_logical_current[..16.min(vendor_logical_current.len())]
                            ),
                        );
                        probe_lz4_decode_variant(
                            "vendor_adjacent_prepared",
                            &vendor_adjacent_prepared,
                            record.logical_size,
                            &record.md5,
                        );
                        if let Ok(decoded) = decompress(
                            &vendor_adjacent_prepared,
                            usize::try_from(record.logical_size).expect("logical size fits usize"),
                        ) {
                            let decoded_md5: [u8; 16] = Md5::digest(&decoded).into();
                            println!(
                                "    vendor_adjacent_probe raw_lz4 decoded_len={} md5_match={} head={}",
                                decoded.len(),
                                decoded_md5 == record.md5,
                                hex_bytes(&decoded[..16.min(decoded.len())]),
                            );
                        }
                    }

                    if let Some(next_record) = candidate_manifest
                        .as_ref()
                        .and_then(|manifest| manifest.records.get(1))
                    {
                        probe_repeating_seed_remaps(
                            "next_candidate_md5",
                            &bytes,
                            record.logical_size,
                            &record.md5,
                            &next_record.md5,
                        );
                    }

                    probe_repeating_seed_remaps(
                        "candidate_crc32_be",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &record.crc32.to_be_bytes(),
                    );
                    probe_repeating_seed_remaps(
                        "candidate_crc32_le",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &record.crc32.to_le_bytes(),
                    );
                    probe_repeating_seed_remaps(
                        "candidate_next_size_be",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &record.next_logical_size.to_be_bytes(),
                    );
                    probe_repeating_seed_remaps(
                        "candidate_next_size_le",
                        &bytes,
                        record.logical_size,
                        &record.md5,
                        &record.next_logical_size.to_le_bytes(),
                    );

                    for extra_len in [16_usize, 32, 64] {
                        let extended = read_bucket_window_bytes(
                            archive.backup_root(),
                            resolved.bucket_segment_id,
                            resolved.bucket_id,
                            resolved.index_entry.bucket_offset,
                            usize::try_from(resolved.index_entry.chunk_size)
                                .expect("chunk size fits usize")
                                + extra_len,
                        )?;
                        probe_extended_lz4_suffixes(
                            &format!("suffix_plus_{extra_len}"),
                            &extended,
                            record.logical_size,
                            &record.md5,
                        );
                    }
                }
                if index < 3 {
                    let raw_crc32 = crc32_ieee(&bytes);
                    let raw_crc32c = crc32c(&bytes);
                    let raw_adler32 = adler32(&bytes);
                    let raw_md5: [u8; 16] = Md5::digest(&bytes).into();
                    let extra_u32 = layout_d_index_offset
                        .map(|bucket_index_offset| {
                            read_bucket_index_extra_u32(
                                archive.backup_root(),
                                resolved.bucket_segment_id,
                                resolved.bucket_id,
                                bucket_index_offset,
                            )
                        })
                        .transpose()?
                        .flatten();
                    let index_record = layout_d_index_offset
                        .map(|bucket_index_offset| {
                            read_bucket_index_record_bytes(
                                archive.backup_root(),
                                resolved.bucket_segment_id,
                                resolved.bucket_id,
                                bucket_index_offset,
                                32,
                            )
                        })
                        .transpose()?;
                    let next_record_head = layout_d_index_offset
                        .map(|bucket_index_offset| {
                            read_bucket_index_record_bytes(
                                archive.backup_root(),
                                resolved.bucket_segment_id,
                                resolved.bucket_id,
                                bucket_index_offset + 0x20,
                                12,
                            )
                        })
                        .transpose()?;
                    println!(
                        "    raw_crc32=0x{raw_crc32:08X} raw_crc32c=0x{raw_crc32c:08X} raw_adler32=0x{raw_adler32:08X} extra_u32={}",
                        extra_u32
                            .map(|value| format!("0x{value:08X}"))
                            .unwrap_or_else(|| "NONE".to_string())
                    );
                    if let Some(index_record) = index_record {
                        let stored_md5 = &index_record[12..28];
                        println!("    index_record32={}", hex_bytes(&index_record));
                        println!(
                            "    raw_md5={} stored_md5={} raw_md5_matches_stored={}",
                            hex_bytes(&raw_md5),
                            hex_bytes(stored_md5),
                            raw_md5.as_slice() == stored_md5
                        );
                    }
                    if let Some(next_record_head) = next_record_head {
                        println!("    next_record_head={}", hex_bytes(&next_record_head));
                    }
                }
                if combined_raw.len() < 256 * 1024 {
                    let remaining_budget = 256 * 1024 - combined_raw.len();
                    let copy_len = remaining_budget.min(bytes.len());
                    combined_raw.extend_from_slice(&bytes[..copy_len]);
                }
                if matches_compare_head {
                    println!("    matched compare head at ref index {index}");
                    break;
                }
                if index >= 12 {
                    break;
                }
            }
        }
    }

    if !combined_raw.is_empty() {
        let jpeg = find_signature_offset(&combined_raw, &[0xFF, 0xD8, 0xFF]);
        let jfif = find_signature_offset(&combined_raw, b"JFIF");
        let exif = find_signature_offset(&combined_raw, b"Exif");
        println!(
            "combined_raw_len={} jpeg_sig={jpeg:?} jfif_sig={jfif:?} exif_sig={exif:?}",
            combined_raw.len()
        );
    }

    Ok(())
}
