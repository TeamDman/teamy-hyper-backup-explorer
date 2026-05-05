use eyre::Result;
use teamy_hyper_backup_explorer::hyper::archive::BackupArchive;
use teamy_hyper_backup_explorer::hyper::vfs::VirtualPath;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let bkpi_path = args
        .next()
        .unwrap_or_else(|| r"J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi".to_string());
    let source_arg = args
        .next()
        .expect("usage: cargo run --example read_virtual_file -- <bkpi> <virtual-path>");

    let archive = BackupArchive::open(&bkpi_path)?;
    let source = VirtualPath::default().resolve(&source_arg)?;
    let bytes = archive.read_virtual_file_bytes(&source)?;
    let head_len = bytes.len().min(16);
    println!(
        "read_ok bytes={} head={}",
        bytes.len(),
        bytes[..head_len]
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join("-")
    );
    Ok(())
}