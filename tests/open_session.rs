use rusqlite::Connection;
use rusqlite::params;
use std::fs::OpenOptions;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use teamy_hyper_backup_explorer::hyper::BackupArchive;
use teamy_hyper_backup_explorer::hyper::Session;
use teamy_hyper_backup_explorer::hyper::VirtualPath;
use tempfile::TempDir;

#[test]
fn backup_archive_resolves_fixture_root() {
    let fixture = TestBackupFixture::create();

    let archive = BackupArchive::open(fixture.bkpi_path()).expect("fixture should open");

    assert_eq!(archive.bkpi_path(), fixture.bkpi_path());
    assert_eq!(archive.backup_root(), fixture.root_path());
}

#[test]
fn backup_status_summarizes_fixture_metadata() {
    let fixture = TestBackupFixture::create();

    let archive = BackupArchive::open(fixture.bkpi_path()).expect("fixture should open");
    let status = archive
        .status()
        .expect("status should read fixture metadata");

    assert_eq!(status.index_version.major, 0);
    assert_eq!(status.index_version.minor, 9);
    assert_eq!(status.index_version.sub_minor, 0);
    assert_eq!(status.target_version.major, 0);
    assert_eq!(status.target_version.minor, 3);
    assert_eq!(status.target_version.sub_minor, 0);
    assert_eq!(status.guard_config.state.as_deref(), Some("ready"));
    assert_eq!(status.local_bucket_db.row_count, 2);
    assert_eq!(status.local_bucket_db.named_row_count, 0);
    assert_eq!(status.local_file_db.row_count, 3);
    assert_eq!(status.local_file_db.named_row_count, 3);
    assert_eq!(status.virtual_file_index.shard_count, 1);
    assert_eq!(status.file_chunk_indexes.len(), 1);
    assert_eq!(status.file_chunk_indexes[0].shard_count, 1);
}

#[test]
fn session_supports_status_and_exit() {
    let fixture = TestBackupFixture::create();

    let mut session = Session::open(fixture.bkpi_path()).expect("fixture should open");
    let status = session.run_line("status").expect("status should succeed");
    assert!(!status.should_exit);
    assert!(status.output.contains("index version: 0.9.0"));
    assert!(status.output.contains("local_file.db: file-bytes="));

    let help = session.run_line("help").expect("help should succeed");
    assert!(help.output.contains("Available commands:"));

    let exit = session.run_line("exit").expect("exit should succeed");
    assert!(exit.should_exit);
    assert_eq!(exit.output, "Goodbye.");
}

#[test]
fn session_supports_pwd_ls_and_cd() {
    let fixture = TestBackupFixture::create();

    let mut session = Session::open(fixture.bkpi_path()).expect("fixture should open");

    let pwd = session.run_line("pwd").expect("pwd should succeed");
    assert_eq!(pwd.output, "/");

    let root_ls = session.run_line("ls").expect("ls should succeed");
    assert!(root_ls.output.contains("DIR  video"));

    session.run_line("cd video").expect("cd should succeed");
    let share_pwd = session.run_line("pwd").expect("pwd should succeed");
    assert_eq!(share_pwd.output, "/video");

    let share_ls = session.run_line("ls").expect("ls should succeed");
    assert!(share_ls.output.contains("DIR  2017"));
    assert!(
        share_ls
            .output
            .contains("FILE README.txt  size=11  off_virtual_file=64")
    );

    session.run_line("cd 2017").expect("cd should succeed");
    let year_pwd = session.run_line("pwd").expect("pwd should succeed");
    assert_eq!(year_pwd.output, "/video/2017");

    let year_ls = session.run_line("ls").expect("ls should succeed");
    assert!(
        year_ls
            .output
            .contains("FILE FHD1000.mov  size=456  off_virtual_file=128")
    );
}

#[test]
fn session_supports_copy() {
    let fixture = TestBackupFixture::create();

    let mut session = Session::open(fixture.bkpi_path()).expect("fixture should open");
    session.run_line("cd video").expect("cd should succeed");

    let destination = fixture
        .root_path()
        .join("copied files")
        .join("README copied.txt");
    let copy_command = format!("copy README.txt \"{}\"", destination.display());
    let response = session
        .run_line(&copy_command)
        .expect("copy should succeed");
    assert!(response.output.contains("Copied /video/README.txt to"));
    assert_eq!(
        std::fs::read(&destination).expect("copied file should exist"),
        b"hello world"
    );
}

#[test]
fn backup_archive_reads_virtual_file_bytes() {
    let fixture = TestBackupFixture::create();

    let archive = BackupArchive::open(fixture.bkpi_path()).expect("fixture should open");
    let source = VirtualPath::default()
        .resolve("/video/README.txt")
        .expect("path should resolve");

    let bytes = archive
        .read_virtual_file_bytes(&source)
        .expect("virtual file bytes should load");

    assert_eq!(bytes, b"hello world");
}

#[test]
fn session_resolves_share_and_directory_names_ignoring_ascii_case() {
    let fixture = TestBackupFixture::create();

    let mut session = Session::open(fixture.bkpi_path()).expect("fixture should open");
    session
        .run_line("cd VIDEO")
        .expect("share lookup should ignore case");
    session
        .run_line("cd albums")
        .expect("directory lookup should ignore case");

    let listing = session.run_line("ls").expect("ls should succeed");
    assert_eq!(listing.output, "<empty>");
}

#[test]
fn session_supports_copy_with_mixed_case_source_path() {
    let fixture = TestBackupFixture::create();

    let mut session = Session::open(fixture.bkpi_path()).expect("fixture should open");

    let destination = fixture
        .root_path()
        .join("copied files")
        .join("README copied mixed-case.txt");
    let copy_command = format!("copy VIDEO/readme.TXT \"{}\"", destination.display());
    let response = session
        .run_line(&copy_command)
        .expect("mixed-case copy should succeed");
    assert!(response.output.contains("Copied /VIDEO/readme.TXT to"));
    assert_eq!(
        std::fs::read(&destination).expect("copied file should exist"),
        b"hello world"
    );
}

struct TestBackupFixture {
    temp_dir: TempDir,
    bkpi_path: PathBuf,
}

impl TestBackupFixture {
    fn create() -> Self {
        let temp_dir = tempfile::tempdir().expect("should create temp dir");
        let root = temp_dir.path().to_path_buf();

        std::fs::create_dir_all(root.join("Config/virtual_file.index"))
            .expect("should create virtual_file.index dir");
        std::fs::create_dir_all(root.join("Config/file_chunk1.index"))
            .expect("should create file_chunk1.index dir");
        std::fs::create_dir_all(root.join("Config/@Share/video"))
            .expect("should create sample share dir");
        std::fs::create_dir_all(root.join("Pool/chunk_index"))
            .expect("should create chunk_index dir");
        std::fs::create_dir_all(root.join("Pool/0/0")).expect("should create pool bucket dir");
        std::fs::create_dir_all(root.join("Guard")).expect("should create Guard dir");

        let bkpi_path = root.join("SynologyHyperBackup.bkpi");
        std::fs::write(&bkpi_path, []).expect("should create bkpi file");
        std::fs::write(
            root.join("Config/index_ver.json"),
            r#"{"major":0,"minor":9,"sub_minor":0}"#,
        )
        .expect("should write index_ver.json");
        std::fs::write(
            root.join("Config/target_ver.json"),
            r#"{"major":0,"minor":3,"sub_minor":0}"#,
        )
        .expect("should write target_ver.json");
        std::fs::write(
            root.join("Guard/config.json"),
            r#"{"issue_fix":3,"last_rollback":0,"last_write_begin":1756222774,"state":"ready","version":1}"#,
        )
        .expect("should write guard config");
        std::fs::write(root.join("Config/virtual_file.index/0.idx"), [0_u8; 256])
            .expect("should write virtual_file shard");
        std::fs::write(root.join("Config/file_chunk1.index/0.idx"), [0_u8; 256])
            .expect("should write file_chunk shard");
        std::fs::write(root.join("Pool/chunk_index/0.idx"), [0_u8; 256])
            .expect("should write chunk_index shard");
        std::fs::write(root.join("Pool/0/0/1.index"), [0_u8; 128])
            .expect("should write bucket index shard");
        std::fs::write(root.join("Pool/0/0/1.bucket"), b"hello world")
            .expect("should write bucket payload");

        create_test_db(
            &root.join("Guard/local_bucket.db"),
            &[
                (
                    7_i64,
                    None,
                    0_i64,
                    100_i64,
                    4096_i64,
                    vec![],
                    5_i64,
                    0_i64,
                    1_i64,
                ),
                (
                    6_i64,
                    None,
                    1_i64,
                    101_i64,
                    2048_i64,
                    vec![0xAA],
                    1_i64,
                    0_i64,
                    2_i64,
                ),
            ],
        );
        create_test_db(
            &root.join("Guard/local_file.db"),
            &[
                (
                    1_i64,
                    Some("Pool/bucketID.counter"),
                    -1_i64,
                    1756222681_i64,
                    8_i64,
                    vec![0x01, 0x02, 0x03, 0x04],
                    1_i64,
                    0_i64,
                    371941000_i64,
                ),
                (
                    1_i64,
                    Some("Pool/file_pool/file_id.counter"),
                    -1_i64,
                    1756076733_i64,
                    8_i64,
                    vec![0x04, 0x05, 0x06, 0x07],
                    1_i64,
                    0_i64,
                    86844200_i64,
                ),
                (
                    1_i64,
                    Some("Config/candidate_chunk.db"),
                    -1_i64,
                    1756222683_i64,
                    8192_i64,
                    vec![0x08, 0x09, 0x0A, 0x0B],
                    1_i64,
                    0_i64,
                    56364600_i64,
                ),
            ],
        );
        create_share_db(&root.join("Config/@Share/video/1.db"));
        create_virtual_file_record(&root.join("Config/virtual_file.index/0.idx"), 64, 1, 64);
        create_virtual_file_record(&root.join("Config/virtual_file.index/0.idx"), 128, 1, 128);
        create_file_chunk_record(&root.join("Config/file_chunk1.index/0.idx"), 64, &[64]);
        create_file_chunk_record(&root.join("Config/file_chunk1.index/0.idx"), 128, &[128]);
        create_chunk_index_descriptor(&root.join("Pool/chunk_index/0.idx"), 64, 1, 32);
        create_chunk_index_descriptor(&root.join("Pool/chunk_index/0.idx"), 128, 1, 64);
        create_bucket_index_entry(&root.join("Pool/0/0/1.index"), 32, b"hello world");
        create_bucket_index_entry(&root.join("Pool/0/0/1.index"), 64, &[0xAB; 456]);
        append_bucket_payload(&root.join("Pool/0/0/1.bucket"), 11, &[0xAB; 456]);

        Self {
            temp_dir,
            bkpi_path,
        }
    }

    fn bkpi_path(&self) -> &Path {
        &self.bkpi_path
    }

    fn root_path(&self) -> &Path {
        self.temp_dir.path()
    }
}

fn create_test_db(
    path: &Path,
    rows: &[(i64, Option<&str>, i64, i64, i64, Vec<u8>, i64, i64, i64)],
) {
    let connection = Connection::open(path).expect("should create sqlite database");
    connection
        .execute(
            "CREATE TABLE file_info (type INTEGER NOT NULL, name TEXT, idx INTEGER, mtime INTEGER, size INTEGER, crc BLOB, status INTEGER, check_status INTEGER, mtime_nsec INTEGER)",
            [],
        )
        .expect("should create file_info table");

    for row in rows {
        connection
            .execute(
                "INSERT INTO file_info (type, name, idx, mtime, size, crc, status, check_status, mtime_nsec) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8],
            )
            .expect("should insert file_info row");
    }
}

fn create_share_db(path: &Path) {
    let connection = Connection::open(path).expect("should create share sqlite database");
    connection
        .execute(
            "CREATE TABLE version_list (name_id_v2 BLOB PRIMARY KEY, pname_id_v2 BLOB, off_virtual_file INTEGER, file_name TEXT, mtime_sec INTEGER, mtime_nsec INTEGER, size INTEGER, ctime_sec INTEGER, ctime_nsec INTEGER, mode INTEGER, dedup_id INTEGER, version_id INTEGER, cand_id INTEGER, status TEXT, inode INTEGER, tag BLOB, cr_time INTEGER, disk_entry_tag BLOB, nlink INTEGER, fs_id INTEGER, middle_file_path TEXT)",
            [],
        )
        .expect("should create version_list table");

    let root_name_id = name_id_from_path(".");
    let albums_name_id = name_id_from_path("Albums");
    let year_name_id = name_id_from_path("2017");
    let readme_name_id = name_id_from_path("README.txt");
    let movie_name_id = name_id_from_path("2017/FHD1000.mov");

    insert_share_row(
        &connection,
        &albums_name_id,
        &root_name_id,
        0,
        "Albums",
        4096,
        0x41C0,
    );

    insert_share_row(
        &connection,
        &year_name_id,
        &root_name_id,
        32,
        "2017",
        4096,
        0x41C0,
    );
    insert_share_row(
        &connection,
        &readme_name_id,
        &root_name_id,
        64,
        "README.txt",
        11,
        0x81C0,
    );
    insert_share_row(
        &connection,
        &movie_name_id,
        &year_name_id,
        128,
        "FHD1000.mov",
        456,
        0x81C0,
    );
}

fn insert_share_row(
    connection: &Connection,
    name_id: &[u8],
    parent_name_id: &[u8],
    off_virtual_file: i64,
    file_name: &str,
    size: i64,
    mode: i64,
) {
    connection
        .execute(
            "INSERT INTO version_list (name_id_v2, pname_id_v2, off_virtual_file, file_name, mtime_sec, mtime_nsec, size, ctime_sec, ctime_nsec, mode, dedup_id, version_id, cand_id, status, inode, tag, cr_time, disk_entry_tag, nlink, fs_id, middle_file_path) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, 0, 0, ?6, 0, 1, 0, 'N', 0, X'', 0, X'', 1, 0, NULL)",
            params![name_id, parent_name_id, off_virtual_file, file_name, size, mode],
        )
        .expect("should insert share row");
}

fn name_id_from_path(path: &str) -> Vec<u8> {
    use md5::Digest;
    use md5::Md5;

    let digest = Md5::digest(path.as_bytes());
    let mut name_id = Vec::with_capacity(20);
    name_id.extend_from_slice(&digest[..4]);
    name_id.extend_from_slice(&digest);
    name_id
}

fn create_virtual_file_record(
    path: &Path,
    offset: u64,
    file_chunk_id: u16,
    file_chunk_offset: u32,
) {
    let mut record = [0_u8; 56];
    record[0..2].copy_from_slice(&file_chunk_id.to_be_bytes());
    record[4..8].copy_from_slice(&(file_chunk_offset + 12).to_be_bytes());
    record[48..50].copy_from_slice(&file_chunk_id.to_be_bytes());
    record[52..56].copy_from_slice(&file_chunk_offset.to_be_bytes());
    write_bytes_at(path, offset, &record);
}

fn create_file_chunk_record(path: &Path, offset: u64, refs: &[u64]) {
    let mut bytes = Vec::with_capacity(12 + refs.len() * 8 + 8);
    bytes.extend_from_slice(&0x89_u32.to_be_bytes());
    bytes.extend_from_slice(&0_u32.to_be_bytes());
    bytes.extend_from_slice(
        &(u32::try_from(refs.len() * 8).expect("ref count should fit in u32")).to_be_bytes(),
    );
    for reference in refs {
        bytes.extend_from_slice(&reference.to_be_bytes());
    }
    bytes.extend_from_slice(&0_u64.to_be_bytes());
    write_bytes_at(path, offset, &bytes);
}

fn create_chunk_index_descriptor(
    path: &Path,
    offset: u64,
    bucket_id: u32,
    bucket_index_offset: u32,
) {
    let mut bytes = [0_u8; 29];
    bytes[0..4].copy_from_slice(&bucket_id.to_be_bytes());
    bytes[4] = 0x85;
    bytes[5..9].copy_from_slice(&bucket_index_offset.to_be_bytes());
    write_bytes_at(path, offset, &bytes);
}

fn create_bucket_index_entry(path: &Path, offset: u64, payload: &[u8]) {
    use md5::Digest;
    use md5::Md5;

    let payload_len = u32::try_from(payload.len()).expect("payload length should fit in u32");
    let mut bytes = Vec::with_capacity(28);
    bytes.extend_from_slice(&payload_len.to_be_bytes());
    let bucket_offset = if offset == 32 { 0_u32 } else { 11_u32 };
    bytes.extend_from_slice(&bucket_offset.to_be_bytes());
    bytes.extend_from_slice(&payload_len.to_be_bytes());
    bytes.extend_from_slice(Md5::digest(payload).as_slice());
    write_bytes_at(path, offset, &bytes);
}

fn append_bucket_payload(path: &Path, offset: u64, payload: &[u8]) {
    write_bytes_at(path, offset, payload);
}

fn write_bytes_at(path: &Path, offset: u64, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .open(path)
        .expect("should open fixture file for patching");
    file.seek(SeekFrom::Start(offset))
        .expect("should seek within fixture file");
    file.write_all(bytes)
        .expect("should write fixture bytes at offset");
}
