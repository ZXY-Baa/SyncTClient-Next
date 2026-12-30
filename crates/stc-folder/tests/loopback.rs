//! 两个引擎在本机 loopback 上真的连一次、同步一个临时目录。

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stc_folder::engine::{FetchJob, FolderSync, PlaceholderHost, SyncReport};
use stc_folder::store::IndexStore;
use stc_identity::DeviceIdentity;
use stc_protocol::messages::FileInfo;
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

    // 再同步一轮：输家的冲突副本也传到赢家，两边各留一份、不重复复制。
    sync_once(&a, &b);
    let a_files = files(&a.root);
    let b_files = files(&b.root);
    assert_eq!(a_files, vec![conflict.clone(), "c.txt".to_owned()]);
    assert_eq!(b_files, vec![conflict.clone(), "c.txt".to_owned()]);
    assert_eq!(read(&a.root, conflict), "BBB");
    assert_eq!(read(&b.root, conflict), "BBB");
    assert_eq!(read(&a.root, "c.txt"), "AAA");
    assert_eq!(read(&b.root, "c.txt"), "AAA");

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

// ---------------------------------------------------------------- 占位符模式

use std::collections::{HashMap, VecDeque};

/// 假的占位符宿主：create_placeholder 建一个同大小的空文件（模仿占位符元数据），
/// 按 FetchJob 把水合数据收下来。
struct FakeHost {
    root: PathBuf,
    created: Vec<String>,
    jobs: VecDeque<FetchJob>,
    transferred: Vec<(String, i64, Vec<u8>)>,
    failed: usize,
    pinned: Vec<String>,
    dehydrated: Vec<String>,
    /// 测试开始时哪些文件算“已水合”（引擎重启后按它重建缓存账本）。
    hydrated: Vec<String>,
    /// 重启后模拟占位符实际落在盘上的区间（引擎用 on_disk_ranges 查询）。
    on_disk: HashMap<String, Vec<(i64, i64)>>,
    /// 模拟真实 CFAPI：transfer 交付的区间自动计入 on_disk（用于刷新账本的测试）。
    /// 默认 false，测试可只通过 on_disk 预置区间来模拟平台丢弃了部分数据。
    auto_track_disk: bool,
    /// 引擎上报过的进度：name → (total, done)。用来检查等慢块时的心跳。
    progress: Vec<(String, i64, i64)>,
}

impl PlaceholderHost for FakeHost {
    fn create_placeholder(&mut self, file: &FileInfo) -> Result<(), String> {
        let rel: PathBuf = file.name.split('/').collect();
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if file.r#type == stc_protocol::messages::FileInfoType::Directory as i32 {
            fs::create_dir_all(&path).map_err(|e| e.to_string())?;
            return Ok(());
        }
        let zeros = vec![0u8; usize::try_from(file.size).unwrap_or(0)];
        fs::write(&path, zeros).map_err(|e| e.to_string())?;
        // 像真的占位符一样：修改时间用对端索引里的（驱逐证明要比对 mtime）。
        {
            let f = fs::OpenOptions::new().write(true).open(&path).map_err(|e| e.to_string())?;
            let when = UNIX_EPOCH
                + Duration::new(
                    u64::try_from(file.modified_s).unwrap_or(0),
                    u32::try_from(file.modified_ns.max(0)).unwrap_or(0),
                );
            f.set_modified(when).map_err(|e| e.to_string())?;
        }
        self.created.push(file.name.clone());
        Ok(())
    }

    fn next_fetch(&mut self) -> Option<FetchJob> {
        if let Some(job) = self.jobs.front() {
            if self.created.contains(&job.name) {
                return self.jobs.pop_front();
            }
        }
        None
    }

    fn transfer(&mut self, job: &FetchJob, offset: i64, data: &[u8]) {
        self.transferred.push((job.name.clone(), offset, data.to_vec()));
        if self.auto_track_disk {
            self.on_disk
                .entry(job.name.clone())
                .or_default()
                .push((offset, offset + data.len() as i64));
        }
        // 把水合出来的字节真的写进文件：冲突测试要在此基础上做本地编辑。
        // 真实 CFAPI 水合不改 mtime，这里也保住原 mtime（驱逐证明要核对它）。
        use std::io::{Seek, SeekFrom, Write};
        let rel: PathBuf = job.name.split('/').collect();
        let path = self.root.join(rel);
        let when = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(u64::try_from(offset).unwrap()))
            .unwrap();
        file.write_all(data).unwrap();
        if let Some(when) = when {
            file.set_modified(when).unwrap();
        }
    }

    fn fail(&mut self, _job: &FetchJob, _offset: i64, _length: i64) {
        self.failed += 1;
    }

    fn progress(&mut self, job: &FetchJob, total: i64, done: i64) {
        self.progress.push((job.name.clone(), total, done));
    }

    fn is_cancelled(&self, _job: &FetchJob) -> bool {
        false
    }

    fn is_pinned(&self, name: &str) -> bool {
        self.pinned.iter().any(|p| p == name)
    }

    fn is_hydrated(&self, name: &str) -> bool {
        self.hydrated.iter().any(|h| h == name)
    }

    fn on_disk_ranges(&self, name: &str) -> Option<Vec<(i64, i64)>> {
        let ranges = self.on_disk.get(name)?;
        let mut sorted = ranges.clone();
        sorted.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (start, end) in sorted {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        Some(merged)
    }

    fn dehydrate(&mut self, name: &str) -> Result<(), String> {
        self.dehydrated.push(name.to_owned());
        Ok(())
    }
}

/// 让 B 以占位符模式跟 A 同步一轮；返回 B 的引擎、宿主和报告。
/// `setup` 可以在开始同步前改 B 的配置（例如缓存上限）。
fn placeholder_round_with<F>(
    a: &Side,
    b: &Side,
    mut host: FakeHost,
    setup: F,
) -> (FolderSync, FakeHost, SyncReport)
where
    F: FnOnce(&mut FolderSync) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let b_id = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let a_id = a.identity.device_id();

    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = accept(tcp, &b_id, Some(a_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_id.device_id());
        sync.enable_placeholder_mode();
        setup(&mut sync);
        let report = sync
            .run_mount(
                &mut host,
                Duration::from_millis(200),
                Some(Duration::from_secs(SECONDS)),
            )
            .unwrap();
        (sync, host, report)
    });

    let conn = connect(&addr, &a.identity, Some(b.identity.device_id())).unwrap();
    let store = IndexStore::open(&a.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &a.root, a.identity.device_id());
    sync.run(Duration::from_secs(SECONDS)).unwrap();

    handle.join().unwrap()
}

/// 让 B 以占位符模式跟 A 同步一轮；返回 B 的宿主（可查看它建了哪些占位符）。
fn placeholder_round(a: &Side, b: &Side, host: FakeHost) -> FakeHost {
    placeholder_round_with(a, b, host, |_| {}).1
}

fn fetch_range_job(name: &str, offset: i64, length: i64, file_size: i64) -> FetchJob {
    FetchJob {
        name: name.to_owned(),
        offset,
        length,
        file_size,
        transfer_key: 1,
        connection_key: 7,
        optional_offset: 0,
        optional_length: 0,
    }
}

fn fetch_job(name: &str, size: i64) -> FetchJob {
    fetch_range_job(name, 0, size, size)
}

#[test]
fn loopback_placeholder_mode_hydrates_on_demand() {
    let base = temp_base("placeholder");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // A 的文件：一个小的，一个多块的（> 128 KiB → 3 块）
    fs::write(a.root.join("small.txt"), b"hello placeholder").unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let b_id = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let a_id = a.identity.device_id();

    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = accept(tcp, &b_id, Some(a_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_id.device_id());
        sync.enable_placeholder_mode();

        let jobs = VecDeque::from([
            FetchJob {
                name: "small.txt".to_owned(),
                offset: 0,
                length: 17,
                file_size: 17,
                transfer_key: 1,
                connection_key: 7,
                optional_offset: 0,
                optional_length: 0,
            },
            FetchJob {
                name: "big.bin".to_owned(),
                offset: 0,
                length: 300_000,
                file_size: 300_000,
                transfer_key: 2,
                connection_key: 7,
                optional_offset: 0,
                optional_length: 0,
            },
        ]);
        let mut host = FakeHost {
            root: b_root.clone(),
            created: Vec::new(),
            jobs,
            transferred: Vec::new(),
            failed: 0,
            pinned: Vec::new(),
            dehydrated: Vec::new(),
            hydrated: Vec::new(),
            on_disk: HashMap::new(),
            auto_track_disk: false,
            progress: Vec::new(),
        };

        let report = sync
            .run_mount(&mut host, Duration::from_millis(200), Some(Duration::from_secs(SECONDS)))
            .unwrap();
        (host.created, host.transferred, host.failed, report, host.dehydrated)
    });

    let conn = connect(&addr, &a.identity, Some(b.identity.device_id())).unwrap();
    let store = IndexStore::open(&a.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &a.root, a.identity.device_id());
    sync.run(Duration::from_secs(SECONDS)).unwrap();

    let (created, transferred, failed, report, dehydrated) = handle.join().unwrap();

    assert!(created.contains(&"small.txt".to_owned()), "占位符：{created:?}");
    assert!(created.contains(&"big.bin".to_owned()), "占位符：{created:?}");
    assert_eq!(failed, 0);
    assert_eq!(report.placeholders, 2);
    assert_eq!(report.downloaded, 0, "占位符模式不该直接下载正文");

    let mut small = Vec::new();
    let mut big_out = vec![0u8; 300_000];
    for (name, offset, data) in &transferred {
        if name == "small.txt" {
            small.extend_from_slice(data);
        } else if name == "big.bin" {
            let start = usize::try_from(*offset).unwrap();
            big_out[start..start + data.len()].copy_from_slice(data);
        }
    }
    assert_eq!(small, b"hello placeholder");
    assert_eq!(big_out, big);
    assert!(dehydrated.is_empty(), "没设上限不该驱逐");

    let _ = fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- 缓存上限 / 驱逐

fn make_cache_host(
    root: PathBuf,
    jobs: VecDeque<FetchJob>,
    pinned: Vec<String>,
) -> FakeHost {
    FakeHost {
        root,
        created: Vec::new(),
        jobs,
        transferred: Vec::new(),
        failed: 0,
        pinned,
        dehydrated: Vec::new(),
        hydrated: Vec::new(),
        on_disk: HashMap::new(),
        auto_track_disk: false,
        progress: Vec::new(),
    }
}

/// 一个文件、缓存上限比它小：水合完就该被驱逐（脱水）。
type Transferred = (String, i64, Vec<u8>);
type CacheRound = (stc_folder::engine::SyncReport, Vec<Transferred>, Vec<String>);

fn run_cache_round(tag: &str, pinned: Vec<String>) -> CacheRound {
    let base = temp_base(&format!("cache-limit-{tag}"));
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    fs::write(a.root.join("only.txt"), b"cache me").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let b_id = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let a_id = a.identity.device_id();

    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = accept(tcp, &b_id, Some(a_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_id.device_id());
        sync.enable_placeholder_mode();
        sync.set_cache_limit(5); // 8 字节的文件放不下 → 得驱逐

        let jobs = VecDeque::from([FetchJob {
            name: "only.txt".to_owned(),
            offset: 0,
            length: 8,
            file_size: 8,
            transfer_key: 1,
            connection_key: 7,
            optional_offset: 0,
            optional_length: 0,
        }]);
        let mut host = make_cache_host(b_root.clone(), jobs, pinned);

        let report = sync
            .run_mount(&mut host, Duration::from_millis(200), Some(Duration::from_secs(SECONDS)))
            .unwrap();
        (report, host.transferred, host.dehydrated)
    });

    let conn = connect(&addr, &a.identity, Some(b.identity.device_id())).unwrap();
    let store = IndexStore::open(&a.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &a.root, a.identity.device_id());
    sync.run(Duration::from_secs(SECONDS)).unwrap();

    let (report, transferred, dehydrated) = handle.join().unwrap();
    assert_eq!(transferred.len(), 1);
    assert_eq!(transferred[0].2, b"cache me");

    let _ = fs::remove_dir_all(&base);
    (report, transferred, dehydrated)
}

#[test]
fn loopback_cache_limit_evicts_after_hydration() {
    let (report, _, dehydrated) = run_cache_round("evict", Vec::new());
    assert_eq!(report.hydrations, 1);
    assert_eq!(report.evicted, 1);
    assert_eq!(dehydrated, vec!["only.txt".to_owned()]);
    assert_eq!(report.placeholders, 1);
}

#[test]
fn loopback_pinned_file_is_not_evicted() {
    let (report, _, dehydrated) = run_cache_round("pinned", vec!["only.txt".to_owned()]);
    assert_eq!(report.hydrations, 1);
    assert_eq!(report.evicted, 0, "固定住的不该被驱逐");
    assert!(dehydrated.is_empty());
}

// ---------------------------------------------------------------- 占位符模式冲突

#[test]
fn loopback_placeholder_conflict_remote_wins_keeps_both_versions() {
    let base = temp_base("placeholder-conflict-remote");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 基线：A 发 c.txt，B 以占位符接收并水合。
    fs::write(a.root.join("c.txt"), "base").unwrap();
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("c.txt", 4)]),
        Vec::new(),
    );
    let host = placeholder_round(&a, &b, host);
    assert!(host.created.contains(&"c.txt".to_owned()));
    assert_eq!(read(&b.root, "c.txt"), "base");

    // 两边离线同时改：A 的版本更新 → A 赢，B 的已水合内容要留成冲突副本。
    fs::write(a.root.join("c.txt"), "AAA").unwrap();
    set_mtime(&a.root.join("c.txt"), 1_700_003_600);
    fs::write(b.root.join("c.txt"), "BBB").unwrap();
    set_mtime(&b.root.join("c.txt"), 1_700_000_000);

    // B 重启：host 报告 c.txt 已水合，引擎才会把它当“有内容”而留副本。
    let mut host2 = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    host2.hydrated.push("c.txt".to_owned());
    let host2 = placeholder_round(&a, &b, host2);

    // B：原文件名换成 A 的占位符（A 的 “AAA” 是 3 字节），B 的 “BBB” 留在冲突副本里。
    let b_files = files(&b.root);
    let b_conflict = b_files
        .iter()
        .find(|n| n.contains(".sync-conflict-"))
        .unwrap_or_else(|| panic!("B 应该保留冲突副本，实际：{b_files:?}"));
    assert_eq!(read(&b.root, b_conflict), "BBB");
    assert_eq!(
        fs::metadata(b.root.join("c.txt")).unwrap().len(),
        3,
        "B 的 c.txt 应换成 A 的占位符"
    );
    assert!(
        host2.created.contains(&"c.txt".to_owned()),
        "换版本要重建占位符：{:?}",
        host2.created
    );
    assert_eq!(read(&a.root, "c.txt"), "AAA");

    // 再同步一轮：B 的冲突副本通告给 A，两边都拿到两个版本。
    let host3 = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    let _host3 = placeholder_round(&a, &b, host3);
    let a_files = files(&a.root);
    let a_conflict = a_files
        .iter()
        .find(|n| n.contains(".sync-conflict-"))
        .unwrap_or_else(|| panic!("A 应该收到 B 的冲突副本，实际：{a_files:?}"));
    assert_eq!(read(&a.root, a_conflict), "BBB");
    assert_eq!(read(&a.root, "c.txt"), "AAA");
    assert_eq!(
        a_files
            .iter()
            .filter(|n| n.contains(".sync-conflict-"))
            .count(),
        1
    );
    assert_eq!(
        files(&b.root)
            .iter()
            .filter(|n| n.contains(".sync-conflict-"))
            .count(),
        1
    );
    assert!(b_conflict.contains(&b.identity.device_id().short()));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_placeholder_conflict_local_wins_keeps_both_versions() {
    let base = temp_base("placeholder-conflict-local");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    fs::write(a.root.join("c.txt"), "base").unwrap();
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("c.txt", 4)]),
        Vec::new(),
    );
    let _host = placeholder_round(&a, &b, host);

    // 两边离线同时改：B（占位符侧，已水合）的 mtime 更新 → B 赢。
    fs::write(a.root.join("c.txt"), "AAA").unwrap();
    set_mtime(&a.root.join("c.txt"), 1_700_000_000);
    fs::write(b.root.join("c.txt"), "BBB").unwrap();
    set_mtime(&b.root.join("c.txt"), 1_700_003_600);

    let mut host2 = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    host2.hydrated.push("c.txt".to_owned());
    let host2 = placeholder_round(&a, &b, host2);

    // B 赢：原文件不动（不换占位符、不另存副本）；A 输，A 的版本留成副本并采用 B 的。
    assert_eq!(read(&b.root, "c.txt"), "BBB");
    assert!(
        !host2.created.contains(&"c.txt".to_owned()),
        "本地胜出不该换自己的文件：{:?}",
        host2.created
    );
    let a_files = files(&a.root);
    let a_conflict = a_files
        .iter()
        .find(|n| n.contains(".sync-conflict-"))
        .unwrap_or_else(|| panic!("A 应该保留它输掉的那份，实际：{a_files:?}"));
    assert_eq!(read(&a.root, a_conflict), "AAA");
    assert_eq!(read(&a.root, "c.txt"), "BBB");
    assert!(a_conflict.contains(&a.identity.device_id().short()));
    assert_eq!(
        a_files
            .iter()
            .filter(|n| n.contains(".sync-conflict-"))
            .count(),
        1
    );

    // B 自己不留副本；它收到的是 A 留的那份 → 建同名占位符（文件名带 A 的设备号）。
    let b_files = files(&b.root);
    let b_conflict = b_files
        .iter()
        .find(|n| n.contains(".sync-conflict-"))
        .unwrap_or_else(|| panic!("B 应该收到 A 的冲突副本占位符，实际：{b_files:?}"));
    assert_eq!(
        b_files
            .iter()
            .filter(|n| n.contains(".sync-conflict-"))
            .count(),
        1,
        "B 只该有 A 那份冲突副本占位符：{b_files:?}"
    );
    assert!(b_conflict.contains(&a.identity.device_id().short()));
    assert_eq!(fs::metadata(b.root.join(b_conflict)).unwrap().len(), 3);
    assert!(
        host2.created.contains(b_conflict),
        "B 没为冲突副本建占位符：{:?}",
        host2.created
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_placeholder_conflict_without_local_content_adopts_remote() {
    let base = temp_base("placeholder-conflict-empty");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 基线：B 只拿到占位符，没有水合（本地没有内容）。
    fs::write(a.root.join("c.txt"), "base").unwrap();
    let host = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    let host = placeholder_round(&a, &b, host);
    assert!(host.created.contains(&"c.txt".to_owned()));

    // A 真改了文件；B 只是占位符被摸了 mtime → 版本分叉成并发，但 B 没有内容。
    fs::write(a.root.join("c.txt"), "AAA").unwrap();
    set_mtime(&a.root.join("c.txt"), 1_700_003_600);
    set_mtime(&b.root.join("c.txt"), 1_700_000_000);

    let host2 = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    let host2 = placeholder_round(&a, &b, host2);

    // B 没内容可留：不造冲突副本（更不能把占位符的零字节当成本地版本），
    // 直接换成 A 的占位符。
    assert_eq!(files(&b.root), vec!["c.txt".to_owned()]);
    assert_eq!(fs::metadata(b.root.join("c.txt")).unwrap().len(), 3);
    assert!(host2.created.contains(&"c.txt".to_owned()));
    // A 保留自己的版本，也不用留副本（B 的版本没内容）。
    assert_eq!(files(&a.root), vec!["c.txt".to_owned()]);
    assert_eq!(read(&a.root, "c.txt"), "AAA");

    let _ = fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- 水合心跳

#[test]
fn loopback_fetch_heartbeat_while_waiting_for_slow_block() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use stc_folder::engine::HydrationProgress;
    use stc_protocol::messages::{
        BlockInfo, Close, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index,
        MessageType, Request, Response,
    };

    let base = temp_base("fetch-heartbeat");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();

    let data = b"a block that takes a while to arrive".to_vec();
    let len = data.len() as i64;
    let file = FileInfo {
        name: "slow.txt".to_owned(),
        size: len,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks: vec![BlockInfo {
            hash: Sha256::digest(&data).to_vec(),
            offset: 0,
            size: i32::try_from(data.len()).unwrap(),
        }],
        r#type: FileInfoType::File as i32,
        block_size: i32::try_from(data.len()).unwrap(),
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "slow".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_id = b.identity.clone();
    let slow = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_id.device_id())).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();
        let request = loop {
            let frame = conn.read_frame().unwrap();
            if frame.message_type == MessageType::Request {
                break Request::decode(frame.payload.as_slice()).unwrap();
            }
        };
        // 模拟一个很慢的块：700ms 后才把 Response 给回来。
        thread::sleep(Duration::from_millis(700));
        let response = Response {
            id: request.id,
            data,
            code: ErrorCode::NoError as i32,
        };
        conn.write_frame(MessageType::Response, &response.encode_to_vec())
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "slow peer done".to_owned(),
            }
            .encode_to_vec(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let conn = connect(&addr, &b.identity, Some(fake_id)).unwrap();
    let store = IndexStore::open(&b.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b.root, b.identity.device_id());
    sync.enable_placeholder_mode();
    sync.set_fetch_heartbeat_interval(Duration::from_millis(100));
    let progress_slot: Arc<Mutex<Option<HydrationProgress>>> = Arc::new(Mutex::new(None));
    sync.set_progress_slot(Arc::clone(&progress_slot));
    let mut host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("slow.txt", len)]),
        Vec::new(),
    );

    // 托盘等 UI 从共享槽里读当前进度；在另一个线程轮询，模拟 tooltip 定时刷新。
    let observed = Arc::clone(&progress_slot);
    let monitoring = Arc::new(AtomicBool::new(true));
    let stop_monitor = Arc::clone(&monitoring);
    let monitor = thread::spawn(move || {
        let mut snapshots = Vec::new();
        while stop_monitor.load(Ordering::Relaxed) {
            let current = observed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(progress) = current {
                if snapshots.last() != Some(&progress) {
                    snapshots.push(progress);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        snapshots
    });

    let report = sync
        .run_mount(
            &mut host,
            Duration::from_millis(200),
            Some(Duration::from_secs(3)),
        )
        .unwrap();
    monitoring.store(false, Ordering::Relaxed);
    let snapshots = monitor.join().unwrap();
    slow.join().unwrap();

    assert_eq!(report.hydrations, 1);
    assert_eq!(host.transferred.len(), 1);
    assert_eq!(host.transferred[0].2, b"a block that takes a while to arrive");
    assert_eq!(host.failed, 0);

    // 等块期间（700ms）done 一直是 0；按 100ms 心跳应该补报过至少一次。
    let heartbeats = host
        .progress
        .iter()
        .filter(|(name, total, done)| name == "slow.txt" && *total == len && *done == 0)
        .count();
    assert!(
        heartbeats >= 1,
        "等慢块时应该补报进度（重置 60 秒 FETCH_DATA 超时）：{:?}",
        host.progress
    );
    let last = host.progress.last().expect("水合完成要有一次最终进度");
    assert_eq!((last.1, last.2), (len, len));

    assert!(
        snapshots.iter().any(|progress| {
            progress.name == "slow.txt" && progress.total == len && progress.done == 0
        }),
        "等慢块期间共享槽里应该能看到当前水合进度：{snapshots:?}"
    );
    assert!(
        progress_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none(),
        "水合结束（完成/取消/失败）后进度槽必须清空"
    );
    assert!(
        snapshots.iter().all(|progress| progress.name == "slow.txt"),
        "进度应指向当前水合的文件：{snapshots:?}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_fetch_pipeline_handles_out_of_order_and_coalesces() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use stc_protocol::messages::{
        BlockInfo, Close, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index,
        MessageType, Request, Response,
    };

    let base = temp_base("fetch-pipeline");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();

    const BLOCK: usize = 4096;
    const BLOCKS: usize = 4;
    let data: Vec<u8> = (0..(BLOCK * BLOCKS) as u32)
        .map(|i| (i % 251) as u8)
        .collect();
    let len = data.len() as i64;
    let file = FileInfo {
        name: "pipeline.bin".to_owned(),
        size: len,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks: (0..BLOCKS)
            .map(|block| BlockInfo {
                hash: Sha256::digest(&data[block * BLOCK..(block + 1) * BLOCK]).to_vec(),
                offset: (block * BLOCK) as i64,
                size: BLOCK as i32,
            })
            .collect(),
        r#type: FileInfoType::File as i32,
        block_size: BLOCK as i32,
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "pipeline".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_id = b.identity.clone();
    let peer_data = data.clone();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_id.device_id())).unwrap();
        conn.set_read_timeout(Duration::from_secs(5)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();

        // 先收齐所有 Request 再回复：如果引擎还是逐块同步，这里会等不到第 2 个而超时。
        let mut requests = Vec::new();
        while requests.len() < BLOCKS {
            let frame = conn.read_frame().expect("等 Request 超时");
            if frame.message_type == MessageType::Request {
                requests.push(Request::decode(frame.payload.as_slice()).unwrap());
            }
        }
        assert!(requests.iter().all(|r| r.name == "pipeline.bin"));

        // 故意逆序回复，引擎必须按文件顺序重组并合并交付。
        for request in requests.iter().rev() {
            let start = usize::try_from(request.offset).unwrap();
            let response = Response {
                id: request.id,
                data: peer_data[start..start + BLOCK].to_vec(),
                code: ErrorCode::NoError as i32,
            };
            conn.write_frame(MessageType::Response, &response.encode_to_vec())
                .unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "pipeline peer done".to_owned(),
            }
            .encode_to_vec(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let conn = connect(&addr, &b.identity, Some(fake_id)).unwrap();
    let store = IndexStore::open(&b.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b.root, b.identity.device_id());
    sync.enable_placeholder_mode();
    let mut host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("pipeline.bin", len)]),
        Vec::new(),
    );
    let report = sync
        .run_mount(
            &mut host,
            Duration::from_millis(200),
            Some(Duration::from_secs(3)),
        )
        .unwrap();
    peer.join().unwrap();

    assert_eq!(report.hydrations, 1);
    assert_eq!(host.failed, 0);
    // 4 个 4 KiB 块共 16 KiB，小于 4 MiB 合并阈值：一次交付，且顺序是文件顺序。
    assert_eq!(host.transferred.len(), 1, "应合并成一次交付：{:?}", host.transferred);
    assert_eq!(host.transferred[0].0, "pipeline.bin");
    assert_eq!(host.transferred[0].1, 0);
    assert_eq!(host.transferred[0].2, data);
    assert!(sync.is_fully_hydrated("pipeline.bin"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_fetch_pipeline_flushes_large_file_in_chunks() {
    let base = temp_base("fetch-pipeline-chunk");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 4.5 MB：超过 4 MiB 合并阈值，必须分多批交付，且最终字节完整。
    let big: Vec<u8> = (0..4_500_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("chunk.bin"), &big).unwrap();

    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("chunk.bin", big.len() as i64)]),
        Vec::new(),
    );
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});
    assert_eq!(report.hydrations, 1);
    assert_eq!(host.failed, 0);
    assert!(
        host.transferred.len() >= 2,
        "超过 4 MiB 应分多批交付：{:?}",
        host.transferred
            .iter()
            .map(|(name, _, data)| (name.clone(), data.len()))
            .collect::<Vec<_>>()
    );
    assert_eq!(sync.hydrated_bytes(), big.len() as i64);
    assert!(sync.is_fully_hydrated("chunk.bin"));

    let mut assembled = vec![0u8; big.len()];
    for (name, offset, data) in &host.transferred {
        if name == "chunk.bin" {
            let start = usize::try_from(*offset).unwrap();
            assembled[start..start + data.len()].copy_from_slice(data);
        }
    }
    assert_eq!(assembled, big);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_eager_download_pipelines_and_streams_to_temp_file() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use stc_protocol::messages::{
        BlockInfo, Close, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index,
        MessageType, Request, Response,
    };
    use std::time::Instant;

    const BLOCK: usize = 4096;
    const BLOCKS: usize = 10;

    let base = temp_base("eager-pipeline");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();

    let data: Vec<u8> = (0..(BLOCK * BLOCKS) as u32)
        .map(|i| (i % 251) as u8)
        .collect();
    let len = data.len() as i64;
    let file = FileInfo {
        name: "stream.bin".to_owned(),
        size: len,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks: (0..BLOCKS)
            .map(|block| BlockInfo {
                hash: Sha256::digest(&data[block * BLOCK..(block + 1) * BLOCK]).to_vec(),
                offset: (block * BLOCK) as i64,
                size: BLOCK as i32,
            })
            .collect(),
        r#type: FileInfoType::File as i32,
        block_size: BLOCK as i32,
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "eager-pipeline".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_id = b.identity.clone();
    let b_root = b.root.clone();
    let peer_data = data.clone();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_id.device_id())).unwrap();
        conn.set_read_timeout(Duration::from_secs(5)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();

        let response_for = |request: &Request| {
            let start = usize::try_from(request.offset).unwrap();
            Response {
                id: request.id,
                data: peer_data[start..start + BLOCK].to_vec(),
                code: ErrorCode::NoError as i32,
            }
        };

        // 先收 8 个 Request（窗口深度）再回复；逐块同步的引擎会在这里超时。
        let mut first = Vec::new();
        while first.len() < 8 {
            let frame = conn.read_frame().expect("等 Request 超时");
            if frame.message_type == MessageType::Request {
                first.push(Request::decode(frame.payload.as_slice()).unwrap());
            }
        }
        assert!(first.iter().all(|r| r.name == "stream.bin"));

        // 只回第 0 块：它应马上被写进临时文件，而不是等整个文件下完。
        let zero = first.iter().find(|r| r.offset == 0).unwrap();
        conn.write_frame(MessageType::Response, &response_for(zero).encode_to_vec())
            .unwrap();
        let temp = b_root.join("stream.bin.stc-tmp");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut streamed = 0u64;
        while Instant::now() < deadline {
            if let Ok(meta) = fs::metadata(&temp) {
                streamed = meta.len();
                if streamed == BLOCK as u64 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            streamed, BLOCK as u64,
            "第一个块应在整个文件下完前流式写入临时文件"
        );

        // 其余 7 块逆序回复：引擎按文件顺序重组写盘，并继续补发后面的请求。
        for request in first.iter().rev() {
            if request.offset != 0 {
                conn.write_frame(
                    MessageType::Response,
                    &response_for(request).encode_to_vec(),
                )
                .unwrap();
            }
        }

        // 窗口释放后还差第 8、9 块，收齐后逆序回复。
        let mut rest = Vec::new();
        while rest.len() < 2 {
            let frame = conn.read_frame().expect("等剩余 Request 超时");
            if frame.message_type == MessageType::Request {
                rest.push(Request::decode(frame.payload.as_slice()).unwrap());
            }
        }
        for request in rest.iter().rev() {
            conn.write_frame(
                MessageType::Response,
                &response_for(request).encode_to_vec(),
            )
            .unwrap();
        }

        thread::sleep(Duration::from_millis(100));
        conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "eager pipeline peer done".to_owned(),
            }
            .encode_to_vec(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let conn = connect(&addr, &b.identity, Some(fake_id)).unwrap();
    let store = IndexStore::open(&b.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b.root, b.identity.device_id());
    let report = sync.run(Duration::from_secs(5)).unwrap();
    peer.join().unwrap();

    assert_eq!(report.downloaded, 1);
    assert_eq!(fs::read(b.root.join("stream.bin")).unwrap(), data);
    assert!(
        !b.root.join("stream.bin.stc-tmp").exists(),
        "下载完成后不应留下临时文件"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_eager_download_failure_cleans_temp_file() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use stc_protocol::messages::{
        BlockInfo, Close, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index,
        MessageType, Request, Response,
    };

    const BLOCK: usize = 4096;
    const BLOCKS: usize = 2;

    let base = temp_base("eager-failure");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();

    let data: Vec<u8> = (0..(BLOCK * BLOCKS) as u32)
        .map(|i| (i % 251) as u8)
        .collect();
    let len = data.len() as i64;
    let file = FileInfo {
        name: "broken.bin".to_owned(),
        size: len,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks: (0..BLOCKS)
            .map(|block| BlockInfo {
                hash: Sha256::digest(&data[block * BLOCK..(block + 1) * BLOCK]).to_vec(),
                offset: (block * BLOCK) as i64,
                size: BLOCK as i32,
            })
            .collect(),
        r#type: FileInfoType::File as i32,
        block_size: BLOCK as i32,
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "eager-failure".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_id = b.identity.clone();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_id.device_id())).unwrap();
        conn.set_read_timeout(Duration::from_secs(5)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();

        // 读第一个 Request，回一个长度对但内容错的块。
        let request = loop {
            let frame = conn.read_frame().expect("等 Request 超时");
            if frame.message_type == MessageType::Request {
                break Request::decode(frame.payload.as_slice()).unwrap();
            }
        };
        let response = Response {
            id: request.id,
            data: vec![0xAB; request.size as usize],
            code: ErrorCode::NoError as i32,
        };
        conn.write_frame(MessageType::Response, &response.encode_to_vec())
            .unwrap();

        thread::sleep(Duration::from_millis(100));
        conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "eager failure peer done".to_owned(),
            }
            .encode_to_vec(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let conn = connect(&addr, &b.identity, Some(fake_id)).unwrap();
    let store = IndexStore::open(&b.dir.join("index.db")).unwrap();
    let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b.root, b.identity.device_id());
    let report = sync.run(Duration::from_secs(5)).unwrap();
    peer.join().unwrap();

    assert_eq!(report.downloaded, 0, "校验失败的下载不应计入成功");
    assert!(
        !b.root.join("broken.bin").exists(),
        "失败的下载不应出现目标文件"
    );
    assert!(
        !b.root.join("broken.bin.stc-tmp").exists(),
        "失败后应清理临时文件"
    );
    let leftovers: Vec<_> = fs::read_dir(&b.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "本地目录不应有残留：{leftovers:?}");

    let _ = fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- 部分水合

#[test]
fn loopback_partial_fetch_counts_delivered_block_bytes_only() {
    let base = temp_base("partial-bytes");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    // 只请求 [0,4096)：块是 128 KiB，引擎实际会把整个第一块交给 Windows。
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_range_job("big.bin", 0, 4096, 300_000)]),
        Vec::new(),
    );
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});
    assert_eq!(report.hydrations, 1);
    assert_eq!(report.placeholders, 1);
    assert_eq!(host.failed, 0);
    assert_eq!(host.transferred.len(), 1);
    assert_eq!(host.transferred[0].2.len(), 131_072);

    // 只算实际交付的块（128 KiB），不能按整文件 300000 记。
    assert_eq!(sync.hydrated_bytes(), 131_072);
    assert!(!sync.is_fully_hydrated("big.bin"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_partial_fetches_covering_the_whole_file_become_complete() {
    let base = temp_base("partial-complete");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    // 第一次只拿第一块；第二次请求余下部分（会重传第一块）。两段并起来覆盖全文件。
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([
            fetch_range_job("big.bin", 0, 4096, 300_000),
            fetch_range_job("big.bin", 4096, 295_904, 300_000),
        ]),
        Vec::new(),
    );
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});
    assert_eq!(report.hydrations, 2);
    assert_eq!(host.failed, 0);
    let transferred_bytes: i64 = host
        .transferred
        .iter()
        .map(|(_, _, data)| data.len() as i64)
        .sum();
    assert_eq!(
        transferred_bytes,
        131_072 + 300_000,
        "第一段 1 块，第二段 3 块（含重复的第一块）"
    );
    assert_eq!(sync.hydrated_bytes(), 300_000);
    assert!(sync.is_fully_hydrated("big.bin"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_partial_fetch_cache_limit_uses_delivered_bytes() {
    let base = temp_base("partial-cache");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_range_job("big.bin", 0, 4096, 300_000)]),
        Vec::new(),
    );
    // 实际只交付 128 KiB；上限 200000 能装下，不该按整文件 300000 误驱逐。
    let (sync, host, report) =
        placeholder_round_with(&a, &b, host, |s| s.set_cache_limit(200_000));
    assert_eq!(sync.hydrated_bytes(), 131_072);
    assert_eq!(report.evicted, 0);
    assert!(
        host.dehydrated.is_empty(),
        "部分水合 128 KiB 未超上限，不该驱逐：{:?}",
        host.dehydrated
    );
    assert!(!sync.is_fully_hydrated("big.bin"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_partial_fetch_can_be_evicted_when_over_limit() {
    let base = temp_base("partial-evict");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_range_job("big.bin", 0, 4096, 300_000)]),
        Vec::new(),
    );
    // 上限 100000，小于已交付的 128 KiB → 这部分也得驱逐。
    let (sync, host, report) =
        placeholder_round_with(&a, &b, host, |s| s.set_cache_limit(100_000));
    assert_eq!(report.evicted, 1);
    assert_eq!(host.dehydrated, vec!["big.bin".to_owned()]);
    assert_eq!(sync.hydrated_bytes(), 0);
    assert!(!sync.is_fully_hydrated("big.bin"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_remote_delete_forgets_hydration_ledger() {
    let base = temp_base("delete-ledger");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 第一轮：A 发 c.txt，B 占位符水合（4 B）。
    fs::write(a.root.join("c.txt"), "base").unwrap();
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("c.txt", 4)]),
        Vec::new(),
    );
    let _ = placeholder_round_with(&a, &b, host, |_| {});
    assert_eq!(read(&b.root, "c.txt"), "base");

    // A 删掉它；B 重启时按属性重建账本（c.txt 已完整水合），然后收到删除。
    fs::remove_file(a.root.join("c.txt")).unwrap();
    let mut host2 = make_cache_host(b.root.clone(), VecDeque::new(), Vec::new());
    host2.hydrated.push("c.txt".to_owned());
    let (sync, host2, _) = placeholder_round_with(&a, &b, host2, |_| {});
    assert_eq!(host2.failed, 0);
    assert!(!b.root.join("c.txt").exists());
    assert_eq!(sync.hydrated_bytes(), 0, "远端删除后水合账本要清掉");
    assert!(!sync.is_fully_hydrated("c.txt"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_startup_restores_partial_ranges_and_completes() {
    let base = temp_base("restore-partial");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    // 第一轮：只水合第一块（128 KiB），其余仍是占位符。
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_range_job("big.bin", 0, 4096, 300_000)]),
        Vec::new(),
    );
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});
    assert_eq!(report.hydrations, 1);
    assert_eq!(sync.hydrated_bytes(), 131_072);
    assert!(!sync.is_fully_hydrated("big.bin"));
    assert!(!host.dehydrated.iter().any(|name| name == "big.bin"));

    // 模拟重启：新宿主 is_hydrated=false，盘上只剩第一块；引擎应从 on_disk_ranges 恢复。
    let mut host2 = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_range_job("big.bin", 131_072, 168_928, 300_000)]),
        Vec::new(),
    );
    host2
        .on_disk
        .insert("big.bin".to_owned(), vec![(0, 131_072)]);
    // 真实 CFAPI 会把交付的块持久化进 ON_DISK；让假宿主也随交付增长。
    host2.auto_track_disk = true;
    // 占位符是上一轮建的；假宿主用 created 判断“这个文件现在存在”。
    host2.created.push("big.bin".to_owned());
    let (sync2, host2, report2) = placeholder_round_with(&a, &b, host2, |_| {});
    assert_eq!(report2.hydrations, 1);
    assert_eq!(host2.failed, 0);
    assert_eq!(
        sync2.hydrated_bytes(),
        300_000,
        "重启后先恢复 [0,131072)，再合并 [131072,300000) 才是完整"
    );
    assert!(sync2.is_fully_hydrated("big.bin"));
    assert_eq!(
        fs::read(b.root.join("big.bin")).unwrap(),
        big,
        "两轮交付的块拼起来应与源文件一致"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_hydration_ledger_prefers_on_disk_ranges() {
    let base = temp_base("ondisk-ledger");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("big.bin"), &big).unwrap();

    let mut host = make_cache_host(
        b.root.clone(),
        VecDeque::from([fetch_job("big.bin", 300_000)]),
        Vec::new(),
    );
    // 假装平台只把第一块真正留在盘上（例如后台/额外多交付的部分被丢弃）。
    host.on_disk
        .insert("big.bin".to_owned(), vec![(0, 131_072)]);
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});

    assert_eq!(report.hydrations, 1);
    assert_eq!(host.failed, 0);
    let delivered: i64 = host
        .transferred
        .iter()
        .map(|(_, _, data)| data.len() as i64)
        .sum();
    assert_eq!(delivered, 300_000, "引擎确实交付了整文件");
    assert_eq!(
        sync.hydrated_bytes(),
        131_072,
        "账本必须按 ON_DISK 区间刷新，不能按交付块累加成 300000"
    );
    assert!(!sync.is_fully_hydrated("big.bin"));

    let _ = fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------- 托盘暂停 / 恢复

#[test]
fn loopback_mount_pause_keeps_reads_but_defers_remote_index() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Instant;
    use stc_protocol::messages::{
        BlockInfo, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index,
        IndexUpdate, MessageType, Request, Response,
    };

    let base = temp_base("mount-pause");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();
    let b_device = b.identity.device_id();

    let first = b"read before pause".to_vec();
    let second = b"read after pause".to_vec();
    let arrived = b"index arrived while paused".to_vec();

    let make_file = |name: &str, data: &[u8], sequence: i64| FileInfo {
        name: name.to_owned(),
        size: data.len() as i64,
        modified_s: 1_700_000_000 + sequence,
        modified_by: 1,
        sequence,
        blocks: vec![BlockInfo {
            hash: Sha256::digest(data).to_vec(),
            offset: 0,
            size: i32::try_from(data.len()).unwrap(),
        }],
        r#type: FileInfoType::File as i32,
        block_size: i32::try_from(data.len()).unwrap(),
        no_permissions: true,
        ..Default::default()
    };

    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![
            make_file("first.txt", &first, 1),
            make_file("second.txt", &second, 2),
        ],
        last_sequence: 2,
    };
    let update = IndexUpdate {
        folder: FOLDER.to_owned(),
        files: vec![make_file("new.txt", &arrived, 3)],
        last_sequence: 3,
        prev_sequence: 2,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "pause".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let pause = Arc::new(AtomicBool::new(false));
    let quit = Arc::new(AtomicBool::new(false));
    let (request_tx, request_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (update_tx, update_rx) = mpsc::channel::<()>();

    let b_pause = Arc::clone(&pause);
    let b_quit = Arc::clone(&quit);
    let b_identity = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let first_len = first.len() as i64;
    let second_len = second.len() as i64;
    let b_thread = thread::spawn(move || {
        let conn = connect(&addr, &b_identity, Some(fake_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_identity.device_id());
        sync.enable_placeholder_mode();
        sync.set_control_flags(b_pause, b_quit);
        let mut host = make_cache_host(
            b_root.clone(),
            VecDeque::from([
                fetch_job("first.txt", first_len),
                fetch_job("second.txt", second_len),
            ]),
            Vec::new(),
        );
        let report = sync
            .run_mount(
                &mut host,
                Duration::from_millis(200),
                Some(Duration::from_secs(SECONDS)),
            )
            .unwrap();
        (host, report)
    });

    let first_peer = first.clone();
    let second_peer = second.clone();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_device)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();

        let read_request = |conn: &mut stc_transport::Connection| -> Option<Request> {
            loop {
                let frame = conn.read_frame().ok()?;
                if frame.message_type == MessageType::Request {
                    return Request::decode(frame.payload.as_slice()).ok();
                }
                if frame.message_type == MessageType::Close {
                    return None;
                }
            }
        };
        let answer = |conn: &mut stc_transport::Connection, request: &Request, data: &[u8]| {
            let response = Response {
                id: request.id,
                data: data.to_vec(),
                code: ErrorCode::NoError as i32,
            };
            conn.write_frame(MessageType::Response, &response.encode_to_vec())
                .unwrap();
        };

        // 第一条读请求到了以后，先让测试线程真正按下暂停，再回响应。
        let Some(first_request) = read_request(&mut conn) else {
            return;
        };
        request_tx.send(()).unwrap();
        let _ = go_rx.recv_timeout(Duration::from_secs(2));
        let first_data = if first_request.name == "first.txt" {
            &first_peer
        } else {
            panic!("unexpected request: {}", first_request.name);
        };
        answer(&mut conn, &first_request, first_data);

        // 第二条读请求是在暂停期间由引擎继续服务的。
        let Some(second_request) = read_request(&mut conn) else {
            return;
        };
        let second_data = if second_request.name == "second.txt" {
            &second_peer
        } else {
            panic!("unexpected request: {}", second_request.name);
        };
        answer(&mut conn, &second_request, second_data);

        // 两条读都在暂停期间完成后，再对端推来一个新文件。
        thread::sleep(Duration::from_millis(120));
        conn.write_frame(MessageType::IndexUpdate, &update.encode_to_vec())
            .unwrap();
        update_tx.send(()).unwrap();

        // 一直陪到引擎结束（Close / EOF）。
        loop {
            match conn.read_frame() {
                Ok(frame) if frame.message_type == MessageType::Close => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    request_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("引擎启动后应该发起第一次读块请求");
    pause.store(true, Ordering::Relaxed);
    go_tx.send(()).unwrap();

    // 暂停不影响按需读：第一条（按下暂停时正在进行）和第二条（暂停后新发起的读）
    // 都应该拿到内容。
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read(b.root.join("first.txt")).ok().as_deref() != Some(first.as_slice())
        || fs::read(b.root.join("second.txt")).ok().as_deref() != Some(second.as_slice())
    {
        assert!(
            Instant::now() < deadline,
            "暂停期间读取占位符仍应按需水合完成"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(pause.load(Ordering::Relaxed));

    update_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("对端应发送 IndexUpdate");
    // 给引擎足够时间读到这帧；如果暂停没生效，此时占位符已经建出来了。
    thread::sleep(Duration::from_millis(500));
    assert!(
        !b.root.join("new.txt").exists(),
        "暂停期间不应处理对端 IndexUpdate 去创建新占位符"
    );

    pause.store(false, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !b.root.join("new.txt").exists() {
        assert!(
            Instant::now() < deadline,
            "恢复后应补处理暂停期间攒下的 IndexUpdate"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let (host, report) = b_thread.join().unwrap();
    peer.join().unwrap();

    assert_eq!(report.hydrations, 2, "两次读取都应在暂停期间完成");
    assert_eq!(host.failed, 0);
    assert!(host.created.contains(&"first.txt".to_owned()), "{:?}", host.created);
    assert!(host.created.contains(&"second.txt".to_owned()), "{:?}", host.created);
    assert!(host.created.contains(&"new.txt".to_owned()), "{:?}", host.created);
    assert_eq!(fs::read(b.root.join("first.txt")).unwrap(), first);
    assert_eq!(fs::read(b.root.join("second.txt")).unwrap(), second);
    assert_eq!(
        fs::metadata(b.root.join("new.txt")).unwrap().len(),
        arrived.len() as u64
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_mount_quit_aborts_slow_fetch() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use stc_folder::engine::HydrationProgress;
    use stc_protocol::messages::{
        BlockInfo, ClusterConfig, FileInfoType, Folder, FolderType, Index, MessageType, Request,
    };

    let base = temp_base("mount-quit");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();
    let b_device = b.identity.device_id();

    let data = b"slow block that never arrives".to_vec();
    let len = data.len() as i64;
    let file = FileInfo {
        name: "slow.txt".to_owned(),
        size: len,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks: vec![BlockInfo {
            hash: Sha256::digest(&data).to_vec(),
            offset: 0,
            size: i32::try_from(data.len()).unwrap(),
        }],
        r#type: FileInfoType::File as i32,
        block_size: i32::try_from(data.len()).unwrap(),
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "quit".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let quit = Arc::new(AtomicBool::new(false));
    let progress: Arc<Mutex<Option<HydrationProgress>>> = Arc::new(Mutex::new(None));
    let (request_tx, request_rx) = mpsc::channel::<()>();

    let b_quit = Arc::clone(&quit);
    let b_progress = Arc::clone(&progress);
    let b_identity = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let b_thread = thread::spawn(move || {
        let conn = connect(&addr, &b_identity, Some(fake_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_identity.device_id());
        sync.enable_placeholder_mode();
        sync.set_control_flags(Arc::new(AtomicBool::new(false)), b_quit);
        sync.set_progress_slot(b_progress);
        let mut host = make_cache_host(
            b_root.clone(),
            VecDeque::from([fetch_job("slow.txt", len)]),
            Vec::new(),
        );
        let report = sync
            .run_mount(
                &mut host,
                Duration::from_millis(200),
                Some(Duration::from_secs(5)),
            )
            .unwrap();
        (host, report)
    });

    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_device)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();
        // 收到块请求后故意不回，等引擎的退出标志中止这次水合。
        loop {
            let frame = conn.read_frame().unwrap();
            if frame.message_type == MessageType::Request {
                let _ = Request::decode(frame.payload.as_slice()).unwrap();
                request_tx.send(()).unwrap();
                break;
            }
            if frame.message_type == MessageType::Close {
                return;
            }
        }
        loop {
            match conn.read_frame() {
                Ok(frame) if frame.message_type == MessageType::Close => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    request_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("引擎应该先发起块请求");
    let started = Instant::now();
    quit.store(true, Ordering::Relaxed);
    let (host, report) = b_thread.join().unwrap();
    let elapsed = started.elapsed();
    peer.join().unwrap();

    assert!(
        elapsed < Duration::from_secs(2),
        "退出应能中止慢块等待，实际用了 {elapsed:?}"
    );
    assert_eq!(report.hydrations, 1);
    assert_eq!(host.failed, 1, "退出时中止的水合要向宿主报告失败");
    assert!(host.transferred.is_empty());
    assert!(
        progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none(),
        "退出时进度槽必须清空"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_optional_hint_prefetches_after_required() {
    let base = temp_base("optional-prefetch");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    // 600_000 B ≈ 5 个 128 KiB 块；只读前 4 KiB，但 Windows 提示后面直到 EOF 都可预取。
    let data: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("opt.bin"), &data).unwrap();

    let mut job = fetch_range_job("opt.bin", 0, 4096, data.len() as i64);
    job.optional_offset = 4096;
    job.optional_length = -1;
    let host = make_cache_host(b.root.clone(), VecDeque::from([job]), Vec::new());
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});

    assert_eq!(report.hydrations, 1, "预取仍属于同一次水合回调");
    assert_eq!(host.failed, 0);
    assert_eq!(fs::read(b.root.join("opt.bin")).unwrap(), data);
    assert!(
        sync.is_fully_hydrated("opt.bin"),
        "Optional 提示的剩余范围应被预取"
    );
    assert_eq!(sync.hydrated_bytes(), data.len() as i64);
    assert_eq!(
        host.transferred.first().map(|(_, offset, _)| *offset),
        Some(0),
        "required 区间必须先交付"
    );
    let total: i64 = host
        .transferred
        .iter()
        .map(|(_, _, bytes)| bytes.len() as i64)
        .sum();
    assert_eq!(total, data.len() as i64, "整文件只应下载一次");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_large_required_suppresses_small_boundary_prefetch() {
    let base = temp_base("optional-sequential-suppress");
    let a = make_side(&base, "a");
    let b = make_side(&base, "b");

    let data: Vec<u8> = (0..2_097_152u32).map(|i| (i % 251) as u8).collect();
    fs::write(a.root.join("seq.bin"), &data).unwrap();

    // 模拟 Windows 的大范围顺序读：先 1 MiB required，紧接着夹一个 4 KiB 的小回调。
    // 第一个回调 required 超过预取阈值；第二个虽然很小，但上一条是大范围，不应启动预取。
    let mut first = fetch_range_job("seq.bin", 0, 1024 * 1024, data.len() as i64);
    first.optional_offset = 1024 * 1024;
    first.optional_length = -1;
    let mut second = fetch_range_job("seq.bin", 1024 * 1024, 4096, data.len() as i64);
    second.optional_offset = 1024 * 1024 + 4096;
    second.optional_length = -1;
    let host = make_cache_host(
        b.root.clone(),
        VecDeque::from([first, second]),
        Vec::new(),
    );
    let (sync, host, report) = placeholder_round_with(&a, &b, host, |_| {});

    assert_eq!(report.hydrations, 2);
    assert_eq!(host.failed, 0);
    assert!(
        !sync.is_fully_hydrated("seq.bin"),
        "大范围 required 之后的小回调不应启动预取"
    );
    let total: i64 = host
        .transferred
        .iter()
        .map(|(_, _, bytes)| bytes.len() as i64)
        .sum();
    assert_eq!(
        total,
        1024 * 1024 + 131_072,
        "只应下载两个 required 区间覆盖的块：1 MiB 块 + 第二个请求的 128 KiB 块"
    );
    assert_eq!(sync.hydrated_bytes(), 1024 * 1024 + 131_072);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn loopback_optional_prefetch_failure_does_not_fail_required_read() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use stc_protocol::messages::{
        BlockInfo, ClusterConfig, ErrorCode, FileInfoType, Folder, FolderType, Index, MessageType,
        Request, Response,
    };

    let base = temp_base("optional-prefetch-failure");
    let b = make_side(&base, "b");
    let fake = DeviceIdentity::generate().unwrap();
    let fake_id = fake.device_id();
    let b_device = b.identity.device_id();

    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let block_size = 131_072usize;
    let blocks: Vec<BlockInfo> = data
        .chunks(block_size)
        .enumerate()
        .map(|(index, chunk)| BlockInfo {
            hash: Sha256::digest(chunk).to_vec(),
            offset: index as i64 * block_size as i64,
            size: i32::try_from(chunk.len()).unwrap(),
        })
        .collect();
    let file = FileInfo {
        name: "opt-fail.bin".to_owned(),
        size: data.len() as i64,
        modified_s: 1_700_000_000,
        modified_by: 1,
        sequence: 1,
        blocks,
        r#type: FileInfoType::File as i32,
        block_size: block_size as i32,
        no_permissions: true,
        ..Default::default()
    };
    let index = Index {
        folder: FOLDER.to_owned(),
        files: vec![file],
        last_sequence: 1,
    };
    let cluster = ClusterConfig {
        folders: vec![Folder {
            id: FOLDER.to_owned(),
            label: "optional failure".to_owned(),
            r#type: FolderType::SendReceive as i32,
            ..Default::default()
        }],
        secondary: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer_data = data.clone();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut conn = accept(tcp, &fake, Some(b_device)).unwrap();
        let _ = conn.read_cluster_config().unwrap();
        conn.send_cluster_config(&cluster).unwrap();
        conn.write_frame(MessageType::Index, &index.encode_to_vec())
            .unwrap();
        loop {
            match conn.read_frame() {
                Ok(frame) if frame.message_type == MessageType::Request => {
                    let request = Request::decode(frame.payload.as_slice()).unwrap();
                    // required 块正常回；Optional 预取块全部报错。
                    let response = if request.offset == 0 {
                        Response {
                            id: request.id,
                            data: peer_data[..block_size].to_vec(),
                            code: ErrorCode::NoError as i32,
                        }
                    } else {
                        Response {
                            id: request.id,
                            data: Vec::new(),
                            code: ErrorCode::NoSuchFile as i32,
                        }
                    };
                    conn.write_frame(MessageType::Response, &response.encode_to_vec())
                        .unwrap();
                }
                Ok(frame) if frame.message_type == MessageType::Close => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let b_identity = b.identity.clone();
    let b_dir = b.dir.clone();
    let b_root = b.root.clone();
    let data_len = data.len() as i64;
    let b_thread = thread::spawn(move || {
        let conn = connect(&addr, &b_identity, Some(fake_id)).unwrap();
        let store = IndexStore::open(&b_dir.join("index.db")).unwrap();
        let mut sync = FolderSync::new(conn, store, FOLDER, FOLDER, &b_root, b_identity.device_id());
        sync.enable_placeholder_mode();
        let mut job = fetch_range_job("opt-fail.bin", 0, 4096, data_len);
        job.optional_offset = 4096;
        job.optional_length = -1;
        let mut host = make_cache_host(b_root.clone(), VecDeque::from([job]), Vec::new());
        let report = sync
            .run_mount(
                &mut host,
                Duration::from_millis(200),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        (sync, host, report)
    });

    let (sync, host, report) = b_thread.join().unwrap();
    peer.join().unwrap();

    assert_eq!(report.hydrations, 1);
    assert_eq!(host.failed, 0, "预取失败不能把 required 读取判成失败");
    let total: i64 = host
        .transferred
        .iter()
        .map(|(_, _, bytes)| bytes.len() as i64)
        .sum();
    assert_eq!(total, block_size as i64, "只应交付 required 覆盖的块");
    assert!(!sync.is_fully_hydrated("opt-fail.bin"));
    assert_eq!(sync.hydrated_bytes(), block_size as i64);
    let local = fs::read(b.root.join("opt-fail.bin")).unwrap();
    assert_eq!(&local[..block_size], &data[..block_size]);

    let _ = fs::remove_dir_all(&base);
}
