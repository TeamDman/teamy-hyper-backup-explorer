use teamy_hyper_backup_explorer::hyper::{BackupArchive, VirtualPath};
fn main() -> eyre::Result<()> {
    let archive = BackupArchive::open(r"J:\nas-ds418j_1.hbk\SynologyHyperBackup.bkpi")?;
    let path = VirtualPath::default().resolve("/photo/pics-2008-08-10-queensu-construction-and-lake-20191227/DSCF5262.JPG")?;
    let bytes = archive.read_virtual_file_bytes(&path)?;
    let head = bytes.iter().take(64).map(|b| format!("{b:02X}")).collect::<Vec<_>>().join("-");
    println!("len={}", bytes.len());
    println!("head={head}");
    Ok(())
}
