//! 两个引擎在本机 loopback 上真的连一次、同步一个临时目录。

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stc_folder::engine::FolderSync;
use stc_folder::store::IndexStore;
use stc_identity::DeviceIdentity;
use stc_transport::{accept, connect};

const FOLDER: &str = "stc-test";
const SECONDS: u64 = 3;

fn temp_base(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stc-loopback-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn set_mtime(path: &Path, secs: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
}

struct Side {
    identity: DeviceIdentity,
    dir: PathBuf,
    root: PathBuf,
}

fn make_side(base: &Path, name: &str) -> Side {
    let dir = base.join(name);
    fs::create_dir_all(dir.join("root")).unwrap();
    Side {
        identity: DeviceIdentity::generate().unwrap(),
        root: dir.join("root"),
        dir,
    }
}

fn sync_once(a: &Side, b: &Side) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let b_id = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let a_id_for_thread = a.identity.device_id();

    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = accept(tcp, &b_id, Some(a_id_for_thread)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_id.device_id());
        sync.run(Duration::from_secs(SECONDS)).map(|_| ())
    });

    let conn = connect(&addr, &a.identity, Some(b.identity.device_id())).unwrap();
    let store = IndexStore::open(&a.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &a.root, a.identity.device_id());
    let a_result = sync.run(Duration::from_secs(SECONDS)).map(|_| ());

    let b_result = handle.join().unwrap();
    a_result.unwrap();
    b_result.unwrap();
}

fn files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect(root, root, &mut out);
    out.sort();
    out
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect(root, &path, out);
        } else {
            out.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

#[test]
fn loopback_sync_is_bidirectional() {
    let base = temp_base("basic");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    fs::write(a.root.join("from-a.txt"), "from A").unwrap();
    fs::write(b.root.join("from-b.txt"), "from B").unwrap();
    fs::create_dir_all(a.root.join("sub")).unwrap();
    fs::write(a.root.join("sub/nested.txt"), "nested").unwrap();

    sync_once(&a, &b);

    assert_eq!(read(&a.root, "from-b.txt"), "from B");
    assert_eq!(read(&b.root, "from-a.txt"), "from A");
    assert_eq!(read(&b.root, "sub/nested.txt"), "nested");
    assert_eq!(files(&a.root), files(&b.root));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_conflict_keeps_both_versions() {
    let base = temp_base("conflict");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 两边都有 c.txt，内容不同；A 的更新（修改时间更晚）→ A 赢。
    fs::write(a.root.join("c.txt"), "AAA").unwrap();
    set_mtime(&a.root.join("c.txt"), 1_700_003_600);
    fs::write(b.root.join("c.txt"), "BBB").unwrap();
    set_mtime(&b.root.join("c.txt"), 1_700_000_000);

    sync_once(&a, &b);

    // 赢家（A 的版本）占原名；输家 B 的版本成了冲突副本。
    assert_eq!(read(&a.root, "c.txt"), "AAA");
    assert_eq!(read(&b.root, "c.txt"), "AAA");

    let b_files = files(&b.root);
    let conflict = b_files
        .iter()
        .find(|n| n.contains(".sync-conflict-"))
        .unwrap_or_else(|| panic!("B 那边应该有冲突副本，实际：{b_files:?}"));
    assert_eq!(read(&b.root, conflict), "BBB");
    assert!(conflict.contains(&b.identity.device_id().short()));
    assert!(b_files.len() >= 2);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_modification_beats_deletion() {
    let base = temp_base("delete-vs-modify");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 先同步出一个两边都有的文件。
    fs::write(a.root.join("d.txt"), "original").unwrap();
    sync_once(&a, &b);
    assert_eq!(read(&b.root, "d.txt"), "original");

    // A 删，B 改（改的修改时间更新）→ 修改应该赢，文件复活。
    fs::remove_file(a.root.join("d.txt")).unwrap();
    fs::write(b.root.join("d.txt"), "modified").unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    set_mtime(&b.root.join("d.txt"), now + 3600);

    sync_once(&a, &b);

    assert_eq!(read(&a.root, "d.txt"), "modified");
    assert_eq!(read(&b.root, "d.txt"), "modified");

    let _ = fs::remove_dir_all(&base);
}