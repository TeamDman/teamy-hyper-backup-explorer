use eyre::Result;
use teamy_hyper_backup_explorer::hyper::archive::BackupArchive;
use teamy_hyper_backup_explorer::hyper::index::ChunkRefResolution;
use teamy_hyper_backup_explorer::hyper::index::explain_chunk_ref_resolution;
use teamy_hyper_backup_explorer::hyper::index::read_bucket_chunk_bytes;
use teamy_hyper_backup_explorer::hyper::index::read_file_chunk_record;
use teamy_hyper_backup_explorer::hyper::index::read_virtual_file_record;
use teamy_hyper_backup_explorer::hyper::index::resolve_aux_chunk_ref;
use teamy_hyper_backup_explorer::hyper::index::resolve_chunk_ref;
use teamy_hyper_backup_explorer::hyper::vfs::VirtualPath;

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn render_resolution(
    label: &str,
    resolution: Result<ChunkRefResolution>,
    bucket_data_dir: &std::path::Path,
) -> Result<String> {
    match resolution? {
        ChunkRefResolution::Skip => Ok(format!("{label}=SKIP")),
        ChunkRefResolution::Data(resolved) => {
            let bytes = read_bucket_chunk_bytes(
                bucket_data_dir,
                resolved.bucket_segment_id,
                resolved.bucket_id,
                resolved.index_entry.bucket_offset,
                resolved.index_entry.chunk_size,
            )?;
            let head_len = 16.min(bytes.len());
            Ok(format!(
                "{label}=bucket={}/{} off=0x{:X} chunk_size={} original_size={} flags=0x{:02X} head={}",
                resolved.bucket_segment_id,
                resolved.bucket_id,
                resolved.index_entry.bucket_offset,
                resolved.index_entry.chunk_size,
                resolved.index_entry.original_size,
                resolved.flags,
                hex_bytes(&bytes[..head_len]),
            ))
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let source_arg = args
        .next()
        .unwrap_or_else(|| "/photo/pool-beaverCres-20191227/SANY4234.JPG".to_string());
    let compare_path = args.next();

    let archive = BackupArchive::open(r"J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi")?;
    let source = VirtualPath::default().resolve(&source_arg)?;
    let entry = archive.resolve_entry(&source)?;
    let off_virtual_file = entry.off_virtual_file.expect("file pointer");
    let backup_root = archive.backup_root();
    let virtual_file_index_dir = backup_root.join("Config").join("virtual_file.index");
    let chunk_index_dir = backup_root.join("Pool").join("chunk_index");
    let bucket_data_dir = backup_root.join("Pool").join("0");
    let virtual_record = read_virtual_file_record(&virtual_file_index_dir, off_virtual_file)?;
    let file_chunk_index_dir = backup_root.join("Config").join(format!(
        "file_chunk{}.index",
        virtual_record.file_chunk_index_id
    ));
    let file_chunk_record = read_file_chunk_record(
        &file_chunk_index_dir,
        u64::from(virtual_record.file_chunk_offset),
    )?;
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

    for (index, chunk_ref) in file_chunk_record
        .chunk_index_refs
        .iter()
        .copied()
        .enumerate()
    {
        if index < 3 {
            let explanation =
                explain_chunk_ref_resolution(&chunk_index_dir, &bucket_data_dir, chunk_ref)?;
            let direct = render_resolution(
                "direct",
                resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, chunk_ref),
                &bucket_data_dir,
            )?;
            let aux = render_resolution(
                "aux",
                resolve_aux_chunk_ref(&chunk_index_dir, &bucket_data_dir, chunk_ref),
                &bucket_data_dir,
            )?;
            println!("    probe: {explanation}");
            println!("    probe: {direct}");
            println!("    probe: {aux}");
        }

        let resolved = resolve_chunk_ref(&chunk_index_dir, &bucket_data_dir, chunk_ref)?;
        match resolved {
            ChunkRefResolution::Skip => {
                println!("{index}: SKIP ref={chunk_ref}");
            }
            ChunkRefResolution::Data(resolved) => {
                let bytes = read_bucket_chunk_bytes(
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
                    "{index}: ref={chunk_ref} bucket={}/{} bucket_off=0x{:X} chunk_size={} original_size={} flags=0x{:02X} match_compare_head={matches_compare_head}",
                    resolved.bucket_segment_id,
                    resolved.bucket_id,
                    resolved.index_entry.bucket_offset,
                    resolved.index_entry.chunk_size,
                    resolved.index_entry.original_size,
                    resolved.flags,
                );
                println!("    head={}", hex_bytes(&bytes[..head_len]));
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

    Ok(())
}
