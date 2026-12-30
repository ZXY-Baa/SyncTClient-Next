//! 一个文件夹、一条连接上的同步：读头、发索引、拉缺的、应答要块。
//!
//! 第一版很直白：单线程，一块一块地要；收到对端的索引就记下来，
//! 缺的文件排进队列，处理完当前帧后依次拉。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use prost::Message;
use sha2::{Digest, Sha256};

use stc_protocol::DeviceId;
use stc_protocol::messages::{
    BlockInfo, Close, ClusterConfig, Device, ErrorCode, FileInfo, FileInfoType, Folder, FolderType,
    Index, IndexUpdate, MessageType, Ping, Request, Response, Vector,
};
use stc_protocol::version_vector::{VersionOrder, VersionVector};
use stc_protocol::wire::Frame;
use stc_transport::{Connection, TransportError};

use crate::FolderError;
use crate::scan;
use crate::store::IndexStore;

/// 一条水合请求：CFAPI 的 FETCH_DATA 回调翻译过来的。
#[derive(Debug, Clone)]
pub struct FetchJob {
    /// 相对路径（建占位符时写进 FileIdentity 的那个名字）
    pub name: String,
    /// Windows 要的区间（未对齐）
    pub offset: i64,
    pub length: i64,
    /// 文件总大小
    pub file_size: i64,
    /// CFAPI 的 TransferKey / ConnectionKey，原样交回去
    pub transfer_key: i64,
    pub connection_key: i64,
    /// Windows `FETCH_DATA` 的 Optional 范围提示起点；没有提示时长度为 0。
    pub optional_offset: i64,
    /// Optional 范围提示长度；0 = 没有提示，负数（`CF_EOF`）表示到文件末尾。
    pub optional_length: i64,
}

/// 当前正在进行的按需水合进度（托盘等 UI 读取）。
///
/// `done` / `total` 是**整个文件**的进度：`total` 是文件大小，`done` 是水合账本里
/// 已有的字节加上本次已交付的字节（近似值，结束时由 ON_DISK 校准）。用文件级进度
/// 是因为 Progressive 后台预取每次只请求 4 KiB，按单次请求算百分比会一直是 0%。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrationProgress {
    /// 相对路径（与索引、占位符 FileIdentity 一致）。
    pub name: String,
    /// 当前文件已水合的字节数（账本 + 本次已交付）。
    pub done: i64,
    /// 文件总大小。
    pub total: i64,
}

/// 把一条 `FETCH_DATA` 请求对齐到 4 KiB 扇区，得到实际要覆盖的 `[start, end)`。
/// 空区间（文件为空 / 起点在文件末尾之后）返回 `None`。
///
/// 引擎和 CFAPI 回调都用它：引擎算要请求的块，回调算排队心跳里报的 total。
#[must_use]
pub fn aligned_fetch_range(offset: i64, length: i64, file_size: i64) -> Option<(i64, i64)> {
    const SECTOR: i64 = 4096;
    let file_size = file_size.max(0);
    let start = offset & !(SECTOR - 1);
    let requested_end = (offset + length).min(file_size);
    let end = ((requested_end + SECTOR - 1) & !(SECTOR - 1)).min(file_size);
    (end > start).then_some((start, end))
}

/// 块请求流水线（占位符水合与 eager 下载共用）：同时在途的请求数上限。
const BLOCK_PIPELINE_DEPTH: usize = 8;
/// 块请求流水线：在途请求的总字节上限（防止大块文件一次占太多内存）。
const BLOCK_PIPELINE_BYTES: i64 = 16 * 1024 * 1024;
/// 水合时一次 `CfExecute(TRANSFER_DATA)` 最多合并多少字节。
const FETCH_TRANSFER_CHUNK: usize = 4 * 1024 * 1024;
/// Optional 预取上限：一次 `FETCH_DATA` 回调里最多额外预取多少字节（按整块、4 KiB 对齐）。
const OPTIONAL_PREFETCH_MAX_BYTES: i64 = 2 * 1024 * 1024;
/// 只有 required 区间不超过这个值时才利用 Optional 预取。
///
/// Windows 对大范围顺序读本来就按大段（实测约 4 MiB）下发 required；此时再预取会与已经排队的
/// required 回调重叠，反而重复下载。预取主要针对小范围读触发的后续小回调。
const OPTIONAL_PREFETCH_MAX_REQUIRED_BYTES: i64 = 512 * 1024;

/// 占位符宿主：CFAPI 适配器实现它，引擎只认这个接口。
pub trait PlaceholderHost {
    /// 对端有更新的版本，内容还没到本地：建/更新占位符。
    fn create_placeholder(&mut self, file: &FileInfo) -> Result<(), String>;
    /// 取一条待办的水合请求；没有就 None。
    fn next_fetch(&mut self) -> Option<FetchJob>;
    /// 交一块数据给 Windows。
    fn transfer(&mut self, job: &FetchJob, offset: i64, data: &[u8]);
    /// 告诉 Windows 这次请求失败了。
    fn fail(&mut self, job: &FetchJob, offset: i64, length: i64);
    /// 报告进度（总长 / 已完成）。
    fn progress(&mut self, job: &FetchJob, total: i64, done: i64);
    /// 这条水合请求被 Windows 取消了吗？
    fn is_cancelled(&self, job: &FetchJob) -> bool;

    // ---- 里程碑 5：缓存 / 固定 / 释放 ----

    /// 这个文件现在是不是有完整内容（不是占位符）？
    fn is_hydrated(&self, _name: &str) -> bool {
        false
    }

    /// 占位符当前实际在磁盘上的水合区间（启动对账用）。
    ///
    /// 不是占位符、或平台不支持查询时返回 `None`，由 `is_hydrated` / 本地索引兜底。
    fn on_disk_ranges(&self, _name: &str) -> Option<Vec<(i64, i64)>> {
        None
    }

    /// 文件是占位符时返回 `(FileIdentity 里存的相对路径, 是否完整水合)`；普通文件返回 `None`。
    ///
    /// 引擎在扫描前用它识别本地改名/移动，扫描时用它避免读取未完整水合的占位符
    /// （读取会触发 `FETCH_DATA`，和引擎线程形成自锁）。
    fn placeholder_info(&self, _name: &str) -> Option<(String, bool)> {
        None
    }

    /// 占位符改名/移动后，把它在 Windows 侧的 FileIdentity 更新为当前相对路径。
    fn update_placeholder_identity(&self, _name: &str) -> Result<(), String> {
        Ok(())
    }

    /// 本地新建/修改的文件上传完成、对端确认后纳管：
    /// 普通文件转成**已水合占位符**（内容保留，不脱水）；已经是占位符的标回 in-sync。
    ///
    /// 返回 `true` 表示确实处理了；默认不支持（测试宿主）返回 `false`。
    fn adopt_after_upload(&self, _name: &str) -> Result<bool, String> {
        Ok(false)
    }

    /// 用户把这个文件设成「始终保留」了吗？
    fn is_pinned(&self, _name: &str) -> bool {
        false
    }

    /// 用户显式点了「释放空间」吗？Windows 会设 FILE_ATTRIBUTE_UNPINNED，
    /// 但不会自己脱水——要 provider 看到之后主动调脱水。
    fn is_unpinned(&self, _name: &str) -> bool {
        false
    }

    /// 水合完成后把 UNPINNED 清回 unspecified（不然刚读过的文件会被当成要释放）。
    fn clear_unpinned(&mut self, _name: &str) {}

    /// 「始终保留」的占位符：主动把内容拉下来。
    fn hydrate(&mut self, _name: &str) -> Result<(), String> {
        Err("这个宿主不支持主动水合".to_owned())
    }

    /// 把文件重新设成「始终保留」（换版本前是 pinned 的，建好新占位符后恢复）。
    fn set_pinned(&mut self, _name: &str) -> Result<(), String> {
        Err("这个宿主不支持设置固定".to_owned())
    }

    /// 文件系统 watcher 攒到的变化（属性 / 名字 / 大小 / mtime）？没有宿主就看不了。
    fn take_fs_dirty(&mut self) -> bool {
        false
    }

    /// 把一个已水合的文件脱水（缓存上限驱逐用）。
    fn dehydrate(&mut self, _name: &str) -> Result<(), String> {
        Err("这个宿主不支持脱水".to_owned())
    }

    /// 平台/用户自己脱水完的文件名（DEHYDRATE_COMPLETION 回调攒下来的）。
    fn take_dehydrated(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// 一次运行的结果，给人看的。
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub downloaded: usize,
    pub served: usize,
    pub updates_sent: usize,
    pub placeholders: usize,
    pub hydrations: usize,
    pub evicted: usize,
}

/// 一个文件的水合账本：已经拿到哪些区间、最近一次水合活动在什么时候。
///
/// Windows 可以对同一个文件分多次、重叠地发 `FETCH_DATA`。只传了文件的一段时
/// 不能算「整个文件已水合」；缓存上限也要按实际拿到的字节算，不能按文件大小算。
#[derive(Debug, Clone)]
struct HydratedFile {
    /// 最近一次水合活动的时间（unix 毫秒）；驱逐按它排队（最久没活动的先）。
    at: i64,
    /// 账本对应的文件大小（字节）。
    size: i64,
    /// 已水合的区间 `[start, end)`，按起点排序、互不重叠。
    ranges: Vec<(i64, i64)>,
}

impl HydratedFile {
    fn empty(size: i64, at: i64) -> Self {
        Self {
            at,
            size: size.max(0),
            ranges: Vec::new(),
        }
    }

    fn full(size: i64, at: i64) -> Self {
        let mut file = Self::empty(size, at);
        if file.size > 0 {
            file.ranges.push((0, file.size));
        }
        file
    }

    /// 记下刚交付的区间（裁剪到文件范围，合并重叠/相邻区间）。
    fn add(&mut self, start: i64, end: i64) {
        let start = start.clamp(0, self.size);
        let end = end.clamp(0, self.size);
        if end <= start {
            return;
        }
        self.ranges.push((start, end));
        self.ranges.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(self.ranges.len());
        for (s, e) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        self.ranges = merged;
    }

    /// 实际在盘上的字节数（区间并集）。
    fn bytes(&self) -> i64 {
        self.ranges.iter().map(|(start, end)| end - start).sum()
    }

    /// 区间是否覆盖整个文件（空文件算完整）。
    fn is_complete(&self) -> bool {
        self.size <= 0
            || self
                .ranges
                .iter()
                .any(|&(start, end)| start <= 0 && end >= self.size)
    }
}

/// Optional 预取计划：按整块选出的块下标、总字节数和提示范围。
#[derive(Debug, Clone)]
struct PrefetchPlan {
    positions: Vec<usize>,
    bytes: i64,
    hint_start: i64,
    hint_end: i64,
}

fn optional_prefetch_allowed(required_total: i64) -> bool {
    required_total > 0 && required_total <= OPTIONAL_PREFETCH_MAX_REQUIRED_BYTES
}

/// 根据 Windows 的 Optional 提示挑选要额外预取的块。
///
/// 约束：
/// - 只选 required 最后一块之后、完整落在 Optional 提示内的块（不拆块、不越过提示末尾）；
/// - 跳过账本里已经完整水合的块；
/// - 总字节数不超过 `max_bytes`（整块预算，放不下下一块就停）。
fn plan_optional_prefetch(
    blocks: &[BlockInfo],
    required_positions: &[usize],
    optional_offset: i64,
    optional_length: i64,
    file_size: i64,
    baseline_ranges: &[(i64, i64)],
    max_bytes: i64,
) -> Option<PrefetchPlan> {
    if optional_length == 0 || file_size <= 0 || max_bytes <= 0 {
        return None;
    }
    let file_size = file_size.max(0);
    let hint_start = optional_offset.clamp(0, file_size);
    let hint_end = if optional_length < 0 {
        file_size
    } else {
        optional_offset
            .saturating_add(optional_length)
            .clamp(0, file_size)
    };
    if hint_end <= hint_start {
        return None;
    }

    let required_last_end = required_positions
        .iter()
        .filter_map(|&position| blocks.get(position))
        .map(|block| block.offset + i64::from(block.size))
        .max()
        .unwrap_or(0);
    // Optional 提示可能从 required 区间内部开始；required 最后一块已经整块交付，
    // 预取从它之后开始。
    let lower = hint_start.max(required_last_end);
    if lower >= hint_end {
        return None;
    }

    let mut plan = PrefetchPlan {
        positions: Vec::new(),
        bytes: 0,
        hint_start,
        hint_end,
    };
    for (position, block) in blocks.iter().enumerate() {
        if required_positions.contains(&position) {
            continue;
        }
        let block_start = block.offset;
        let block_end = block_start + i64::from(block.size);
        if block_start < lower || block_end > hint_end {
            continue;
        }
        if baseline_ranges
            .iter()
            .any(|&(start, end)| start <= block_start && end >= block_end)
        {
            continue;
        }
        let block_bytes = i64::from(block.size);
        if block_bytes <= 0 {
            continue;
        }
        if plan.bytes + block_bytes > max_bytes {
            break;
        }
        plan.positions.push(position);
        plan.bytes += block_bytes;
        if plan.bytes >= max_bytes {
            break;
        }
    }
    (!plan.positions.is_empty()).then_some(plan)
}

/// 一次块拉取阶段（required 或 optional 预取）的结果。
struct RangeFetch {
    delivered: Vec<(i64, i64)>,
    delivered_bytes: i64,
    outcome: RangeOutcome,
}

enum RangeOutcome {
    Completed,
    Cancelled,
    Quit,
    Failed(String),
}

/// 一个文件夹的同步状态。
pub struct FolderSync {
    conn: Connection,
    store: IndexStore,
    folder_id: String,
    label: String,
    root: PathBuf,
    own: DeviceId,
    peer: DeviceId,
    next_request_id: i32,
    last_sent: i64,
    queue: VecDeque<FileInfo>,
    report: SyncReport,
    closing: bool,
    placeholder: bool,
    placeholder_queue: VecDeque<FileInfo>,
    /// 缓存上限（字节）；0 = 不限。
    cache_limit: i64,
    /// 等块时多久补报一次进度。Windows 的 FETCH_DATA 回调 60 秒收不到任何进度
    /// 就会失败；等一个慢块时不能一直不吭声。
    fetch_heartbeat: Duration,
    /// 已水合的缓存账本：name → 已拿到的区间。
    hydrated: HashMap<String, HydratedFile>,
    /// 驱逐失败/暂不能驱逐的文件，到这个时刻之前不再试。
    evict_retry: HashMap<String, Instant>,
    /// 已经为「始终保留」发过水合请求的文件（别每轮重复发）。
    pin_hydrate_requested: HashSet<String>,
    /// 用户点了「释放空间」（UNPINNED）还没成功脱水的文件 —— 重试要记住，
    /// 不能只靠 watcher 那一轮的 dirty 标志（那次可能因为「文件在用」失败）。
    user_release_pending: HashSet<String>,
    /// 占位符重试队列（换版本时旧文件删不掉 → 过 2 秒再试）。
    placeholder_retry: Vec<(FileInfo, Instant)>,
    /// 正在换版本的条目：这期间磁盘上暂时没它，别当成本地删除。
    replace_in_flight: HashSet<String>,
    /// 换版本前是「始终保留」的：新占位符建好后把 pin 恢复。
    replace_restore_pin: HashSet<String>,
    /// 本地新建/修改、等对端确认版本后再纳管为已水合占位符的文件。
    manage_pending: HashSet<String>,
    /// 纳管失败后的重试时间。
    manage_retry: HashMap<String, Instant>,
    /// 下一次循环是否检查待纳管队列（由扫描变化或对端索引更新触发，避免每轮全量重查）。
    manage_check: bool,
    /// 托盘「暂停同步」：暂停后台同步、扫描、纳管与驱逐；用户读取触发的按需水合照常服务。
    pause_flag: Option<Arc<AtomicBool>>,
    /// 托盘「退出」：让主循环和进行中的水合尽快结束。
    quit_flag: Option<Arc<AtomicBool>>,
    /// 当前正在进行的按需水合进度槽；None 表示空闲（或没接 UI）。
    progress_slot: Option<Arc<Mutex<Option<HydrationProgress>>>>,
    /// 暂停期间收到的对端帧（Request / Index / IndexUpdate），恢复后按顺序处理。
    paused_frames: VecDeque<Frame>,
    /// 粗粒度顺序读检测：同一文件上一个 FETCH_DATA 的 required 是否是大范围（>阈值）。
    /// Windows 的大范围顺序读中间可能夹一个 4 KiB 小回调；用它避免在这类小回调上启动
    /// Optional 预取，否则会和已经排队的下一条大 required 回调重叠、重复下载。
    last_required_large: HashSet<String>,
}

impl FolderSync {
    /// 用一条已经 TLS + Hello 的连接开始。
    #[must_use]
    pub fn new(
        conn: Connection,
        store: IndexStore,
        folder_id: &str,
        label: &str,
        root: &Path,
        own: DeviceId,
    ) -> Self {
        let peer = conn.device_id();
        Self {
            conn,
            store,
            folder_id: folder_id.to_owned(),
            label: label.to_owned(),
            root: root.to_path_buf(),
            own,
            peer,
            next_request_id: 0,
            last_sent: 0,
            queue: VecDeque::new(),
            report: SyncReport::default(),
            closing: false,
            placeholder: false,
            placeholder_queue: VecDeque::new(),
            cache_limit: 0,
            fetch_heartbeat: Duration::from_secs(10),
            hydrated: HashMap::new(),
            evict_retry: HashMap::new(),
            pin_hydrate_requested: HashSet::new(),
            user_release_pending: HashSet::new(),
            placeholder_retry: Vec::new(),
            replace_in_flight: HashSet::new(),
            replace_restore_pin: HashSet::new(),
            manage_pending: HashSet::new(),
            manage_retry: HashMap::new(),
            manage_check: false,
            pause_flag: None,
            quit_flag: None,
            progress_slot: None,
            paused_frames: VecDeque::new(),
            last_required_large: HashSet::new(),
        }
    }

    /// 设置缓存上限（字节）；0 表示不限。
    pub fn set_cache_limit(&mut self, bytes: i64) {
        self.cache_limit = bytes;
    }

    /// 等一个块时，最迟多久补报一次进度（默认 10 秒；Windows 的 FETCH_DATA
    /// 回调 60 秒没收到进度就超时）。主要给测试调短用。
    pub fn set_fetch_heartbeat_interval(&mut self, interval: Duration) {
        self.fetch_heartbeat = interval;
    }

    /// 接上托盘等外部控制标志（暂停 / 退出）。在 `run_mount` 前调用。
    pub fn set_control_flags(&mut self, pause: Arc<AtomicBool>, quit: Arc<AtomicBool>) {
        self.pause_flag = Some(pause);
        self.quit_flag = Some(quit);
    }

    /// 接上当前水合进度槽（托盘 tooltip 用）。水合开始、交付和结束时更新。
    pub fn set_progress_slot(&mut self, slot: Arc<Mutex<Option<HydrationProgress>>>) {
        self.progress_slot = Some(slot);
    }

    fn pause_requested(&self) -> bool {
        self.pause_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn quit_requested(&self) -> bool {
        self.quit_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn set_progress(&self, progress: Option<HydrationProgress>) {
        if let Some(slot) = &self.progress_slot {
            let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = progress;
        }
    }

    /// 现在缓存里有多少已水合的字节（按实际区间算；部分水合只算拿到的那一段）。
    #[must_use]
    pub fn hydrated_bytes(&self) -> i64 {
        self.hydrated.values().map(HydratedFile::bytes).sum()
    }

    /// 这个文件当前是否完整水合（占位符模式下：全部区间都拿到了）。
    #[must_use]
    pub fn is_fully_hydrated(&self, name: &str) -> bool {
        self.hydrated
            .get(name)
            .is_some_and(HydratedFile::is_complete)
    }

    /// 打开占位符模式（Windows Cloud Files）：对端的更新不拉正文，只建占位符，
    /// 被读的时候再由 `run_mount` 里的水合请求按块取。
    pub fn enable_placeholder_mode(&mut self) {
        self.placeholder = true;
    }

    /// 要下载的条目：普通模式进下载队列；占位符模式进占位符队列。
    fn enqueue(&mut self, file: FileInfo) {
        if self.placeholder {
            self.placeholder_queue.push_back(file);
        } else {
            self.queue.push_back(file);
        }
    }

    /// 握手之后、进入循环之前：读超时、扫本地、ClusterConfig、首包 Index。
    fn begin(
        &mut self,
        timeout: Duration,
        host: Option<&dyn PlaceholderHost>,
    ) -> Result<(), FolderError> {
        // 读超时调短：超时不是错误，是看一眼本地有没有变化的时机。
        let _ = self.conn.set_read_timeout(timeout);

        // 0. 占位符改名/移动对账：先迁移本地索引/账本，扫描时就不会把新名字
        //    当成新文件去读内容（未完整水合的占位符一读就会触发水合 → 自锁）。
        let renames = match host {
            Some(host) => self.reconcile_placeholder_renames(host)?,
            None => Vec::new(),
        };

        // 1. 扫一遍本地（新建的条目拿序号）
        let initial = match host {
            Some(host) => scan::scan_with_skip_and_probe(
                &self.root,
                &self.store,
                self.own,
                &HashSet::new(),
                &|name| host.placeholder_info(name).map(|(_, hydrated)| hydrated),
            )?,
            None => scan::scan(&self.root, &self.store, self.own)?,
        };
        let our_index_id = self.store.index_id()?;
        let our_max = self.store.last_sequence()?;
        println!(
            "[扫描] {} 个本地变化，索引 ID {our_index_id}，最大序号 {our_max}",
            initial.len() + renames.len()
        );

        // 2. 先发我们的 ClusterConfig —— 两边都先发再读，不互相等。
        //    对端设备那一项说自己什么都不知道（index_id 0）——这正是实情：
        //    对端的索引我们每次连接都当作全量重收，不做 delta。
        let own_device = Device {
            id: self.own.as_bytes().to_vec(),
            max_sequence: our_max,
            index_id: our_index_id,
            ..Default::default()
        };
        let peer_device = Device {
            id: self.peer.as_bytes().to_vec(),
            max_sequence: 0,
            index_id: 0,
            ..Default::default()
        };
        let cluster = ClusterConfig {
            folders: vec![Folder {
                id: self.folder_id.clone(),
                label: self.label.clone(),
                r#type: FolderType::SendReceive as i32,
                stop_reason: 0,
                devices: vec![own_device, peer_device],
            }],
            secondary: false,
        };
        self.conn.send_cluster_config(&cluster)?;

        // 3. 读对端的 ClusterConfig
        let peer_cc = self.conn.read_cluster_config()?;
        let has_folder = peer_cc.folders.iter().any(|f| f.id == self.folder_id);
        println!(
            "[对端 ClusterConfig] {} 个文件夹，{}我们的文件夹",
            peer_cc.folders.len(),
            if has_folder { "有" } else { "没有" }
        );

        // 4. 首包：Index（全量，只含序号 > 0 的）
        let mine = self.store.local_since(0)?;
        let last = mine.last().map_or(0, |f| f.sequence);
        let index = Index {
            folder: self.folder_id.clone(),
            files: mine,
            last_sequence: last,
        };
        self.conn
            .write_frame(MessageType::Index, &index.encode_to_vec())?;
        self.last_sent = last;
        Ok(())
    }

    /// 握手之后的整段流程。
    pub fn run(&mut self, duration: Duration) -> Result<SyncReport, FolderError> {
        self.begin(Duration::from_millis(1000), None)?;

        // 5. 事件循环
        let started = Instant::now();
        loop {
            match self.conn.read_frame() {
                Ok(frame) => {
                    self.handle(&frame)?;
                    if self.closing {
                        break;
                    }
                    self.drain_queue()?;
                }
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.tick(None)?;
                    if started.elapsed() >= duration {
                        break;
                    }
                }
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    println!("[结束] 对端断开了连接");
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }

        let _ = self.conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "stc-sync done".to_owned(),
            }
            .encode_to_vec(),
        );
        Ok(self.report.clone())
    }

    /// 占位符模式的主循环（Windows Cloud Files）。
    ///
    /// 前面跟 `run` 一样：扫本地 → ClusterConfig → Index。区别是：对端有更新
    /// 时不下载正文，交给 host 建占位符；host 转来的 FETCH_DATA 水合请求在
    /// 这里处理——按块向对端要，校验完直接交给 Windows。
    pub fn run_mount(
        &mut self,
        host: &mut dyn PlaceholderHost,
        poll_timeout: Duration,
        duration: Option<Duration>,
    ) -> Result<SyncReport, FolderError> {
        self.begin(poll_timeout, Some(host))?;
        self.reconcile_startup(host);
        self.seed_manage_pending(host)?;
        let started = Instant::now();
        let mut last_scan = Instant::now();

        loop {
            if self.quit_requested() {
                break;
            }
            if let Some(limit) = duration {
                if started.elapsed() >= limit {
                    break;
                }
            }

            // 暂停也不阻断按需水合：用户读占位符时必须继续供块，否则资源管理器会挂住。
            while let Some(job) = host.next_fetch() {
                if self.quit_requested() {
                    break;
                }
                self.serve_fetch(&job, host)?;
            }
            if self.quit_requested() {
                break;
            }
            self.apply_dehydrated(host)?;

            // 恢复后先把暂停期间攒下的对端帧按顺序处理掉。
            while !self.pause_requested() && !self.quit_requested() {
                let Some(frame) = self.paused_frames.pop_front() else {
                    break;
                };
                self.handle_mount_frame(frame, host, false)?;
                if self.closing {
                    break;
                }
            }
            if self.closing || self.quit_requested() {
                break;
            }

            // 暂停时后台维护全部停住：不建/更新占位符、不扫盘、不上传纳管、
            // 不固定水合、不驱逐；dirty 标志和待处理帧留着恢复后再处理。
            if !self.pause_requested() {
                self.drain_placeholders(host)?;

                // 文件系统 watcher 攒到的变化（属性 / 名字 / 大小 / mtime）才扫盘；
                // 每 5 秒兜底扫一次，防漏事件。
                let dirty = host.take_fs_dirty();
                if dirty || last_scan.elapsed() >= Duration::from_secs(5) {
                    self.tick(Some(host))?;
                    self.hydrate_pinned(host)?;
                    last_scan = Instant::now();
                }
                if self.manage_check {
                    self.manage_check = false;
                    self.process_manage_pending(host)?;
                }
                self.evict_if_needed(host, dirty)?;
            }

            match self.conn.read_frame() {
                Ok(frame) => {
                    let paused = self.pause_requested();
                    self.handle_mount_frame(frame, host, paused)?;
                    if self.closing {
                        break;
                    }
                }
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    // duration 在循环顶部统一检查（暂停期间对端持续来帧时也能按时退出）。
                }
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    println!("[结束] 对端断开了连接");
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }

        let _ = self.conn.write_frame(
            MessageType::Close,
            &Close {
                reason: "stc-mount done".to_owned(),
            }
            .encode_to_vec(),
        );
        Ok(self.report.clone())
    }

    /// 处理主循环读到的一条帧。
    ///
    /// 暂停时把对端发起的 `Request` / `Index` / `IndexUpdate` 先攒起来，恢复后按到达顺序
    /// 处理；`Ping` / `Close` 等连接控制帧不受暂停影响，避免暂停期间连接掉线。
    /// 正在进行的按需水合（`serve_fetch`）自己也会把这几类帧攒进同一个队列。
    fn handle_mount_frame(
        &mut self,
        frame: Frame,
        host: &mut dyn PlaceholderHost,
        allow_stash: bool,
    ) -> Result<(), FolderError> {
        if allow_stash
            && matches!(
                frame.message_type,
                MessageType::Request | MessageType::Index | MessageType::IndexUpdate
            )
        {
            self.paused_frames.push_back(frame);
            return Ok(());
        }
        if frame.message_type == MessageType::Request {
            self.serve_request_mount(&frame.payload, host)?;
        } else {
            self.handle(&frame)?;
        }
        Ok(())
    }

    /// 把对端索引里「要但还没有」的条目交给 host 建占位符，建完记进本地索引
    /// （序号 0：不是我们通告的，只是记着「这里已经有一个占位符了」）。
    fn drain_placeholders(&mut self, host: &mut dyn PlaceholderHost) -> Result<(), FolderError> {
        // 到点的重试回到队列。
        if !self.placeholder_retry.is_empty() {
            let now = Instant::now();
            let mut i = 0;
            while i < self.placeholder_retry.len() {
                if self.placeholder_retry[i].1 <= now {
                    let (file, _) = self.placeholder_retry.remove(i);
                    self.placeholder_queue.push_back(file);
                } else {
                    i += 1;
                }
            }
        }

        while let Some(file) = self.placeholder_queue.pop_front() {
            if matches!(self.decide(&file)?, Decision::Nothing) {
                self.replace_in_flight.remove(&file.name);
                continue;
            }

            // 本地已有同名条目（旧版本的占位符，或者已水合的旧内容）：
            // 对端给了更新的版本 → 先删旧的，再按新版本重建占位符。
            // （CfUpdatePlaceholder 也能改元数据，但 DEHYDRATE 要求不是 pinned、
            //   要 in-sync、还要独占句柄 —— 删了重建更省事，pinned 的记下来恢复。）
            if let Some(local) = self.store.local(&file.name)? {
                if !local.deleted {
                    self.replace_in_flight.insert(file.name.clone());
                    let path = self.local_path(&file.name)?;
                    let was_pinned = host.is_pinned(&file.name);
                    match std::fs::remove_file(&path) {
                        Ok(()) => {
                            println!(
                                "[更新] {}：对端有新版本（{} → {} 字节），换占位符",
                                file.name, local.size, file.size
                            );
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            println!("[更新] {}：旧文件删不掉（{e}），2 秒后再试", file.name);
                            self.placeholder_retry
                                .push((file.clone(), Instant::now() + Duration::from_secs(2)));
                            continue;
                        }
                    }
                      // 旧内容的账清掉
                      self.forget_hydration(&file.name);
                    if was_pinned {
                        self.replace_restore_pin.insert(file.name.clone());
                    }
                }
            }

            match host.create_placeholder(&file) {
                Ok(()) => {
                    let path = self.local_path(&file.name)?;
                    let meta = std::fs::metadata(&path)?;
                    let (modified_s, modified_ns) =
                        scan::split_time(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
                    let mut local = file.clone();
                    local.sequence = 0;
                    local.modified_s = modified_s;
                    local.modified_ns = modified_ns;
                    self.store.put_local(&local)?;
                    self.report.placeholders += 1;
                    self.replace_in_flight.remove(&file.name);
                    println!("[占位符] {}", file.name);

                    // 换版本前是「始终保留」的：恢复 pin → hydrate_pinned 会拉新内容。
                    if self.replace_restore_pin.remove(&file.name) {
                        match host.set_pinned(&file.name) {
                            Ok(()) => println!("[更新] {}：恢复「始终保留」", file.name),
                            Err(e) => println!("[更新] {}：恢复 pin 失败：{e}", file.name),
                        }
                    }
                }
                Err(e) => {
                    println!("[占位符失败] {}：{e}，2 秒后再试", file.name);
                    self.replace_in_flight.insert(file.name.clone());
                    self.placeholder_retry
                        .push((file.clone(), Instant::now() + Duration::from_secs(2)));
                }
            }
        }
        Ok(())
    }

    /// 处理一条水合请求：把覆盖要的区间的块向对端要回来，逐块校验后交给 host。
    ///
    /// required 区间先按窗口流水线取完并交付（Windows 的待处理 IO 这时就能完成）；
    /// 若 FETCH_DATA 带了 Optional 提示，再在同一个回调里对提示范围做有上限的预取。
    /// 预取失败/取消只放弃预取，不影响已经交付的 required 读取。块请求按窗口流水线发送
    /// （多块在途），响应按 id 对应回块；收到的块先按文件顺序攒成连续段，再合并交给
    /// Windows。这样对端准备下一块时本地可以校验/传输当前块，也把多次
    /// `CfExecute(TRANSFER_DATA)` 合并成更少的调用。
    fn serve_fetch(
        &mut self,
        job: &FetchJob,
        host: &mut dyn PlaceholderHost,
    ) -> Result<(), FolderError> {
        const SECTOR: i64 = 4096;

        let Some(peer_file) = self.store.peer(&job.name)? else {
            println!("[水合] {}：对端索引里没有这个文件", job.name);
            host.fail(job, job.offset & !(SECTOR - 1), job.length.max(1));
            return Ok(());
        };

        let file_size = peer_file.size.max(0);
        let Some((start, end)) = aligned_fetch_range(job.offset, job.length, file_size) else {
            return Ok(());
        };

        self.report.hydrations += 1;
        println!("[水合] {} [{start}..{end})", job.name);
        let required_total = end - start;
        let baseline_hydrated = self
            .hydrated
            .get(&job.name)
            .map_or(0, HydratedFile::bytes)
            .min(file_size);
        self.set_progress(Some(HydrationProgress {
            name: job.name.clone(),
            done: baseline_hydrated,
            total: file_size,
        }));

        // 覆盖 required 区间的块（按文件顺序）。
        let required_positions: Vec<usize> = peer_file
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| {
                let block_end = block.offset + i64::from(block.size);
                block_end > start && block.offset < end
            })
            .map(|(position, _)| position)
            .collect();

        let required = self.fetch_block_range(
            host,
            job,
            &peer_file,
            &required_positions,
            "水合",
            required_total,
            file_size,
            baseline_hydrated,
            0,
        );
        let mut delivered = required.delivered;
        let required_delivered = required.delivered_bytes;
        let required_reported = required_delivered.min(required_total);
        match required.outcome {
            RangeOutcome::Completed => {}
            RangeOutcome::Cancelled => {
                self.set_progress(None);
                self.finish_hydration(host, &job.name, file_size, &delivered);
                println!("[水合] {}：取消了", job.name);
                return Ok(());
            }
            RangeOutcome::Quit => {
                self.set_progress(None);
                host.fail(job, start, required_total);
                self.finish_hydration(host, &job.name, file_size, &delivered);
                println!("[水合] {}：正在退出", job.name);
                return Ok(());
            }
            RangeOutcome::Failed(error) => {
                self.set_progress(None);
                host.fail(job, start, required_total);
                self.finish_hydration(host, &job.name, file_size, &delivered);
                println!("[水合] {}：{error}", job.name);
                return Ok(());
            }
        }

        // Optional 预取：只有 required 已经成功交付之后才做，失败/取消不回头影响 required。
        let baseline_ranges = self
            .hydrated
            .get(&job.name)
            .map(|entry| entry.ranges.clone())
            .unwrap_or_default();
        let mut prefetch_done: i64 = 0;
        // Windows 的大范围顺序读会按大段下发 required，中间可能夹一个 4 KiB 的小回调；
        // 只要上一个回调是大范围，就先不在这个小回调上预取，避免和下一条大 required 重叠。
        let small_required = optional_prefetch_allowed(required_total);
        let previous_was_large = self.last_required_large.contains(&job.name);
        if small_required {
            self.last_required_large.remove(&job.name);
        } else {
            self.last_required_large.insert(job.name.clone());
        }
        let prefetch_plan = if small_required && !previous_was_large {
            plan_optional_prefetch(
                &peer_file.blocks,
                &required_positions,
                job.optional_offset,
                job.optional_length,
                file_size,
                &baseline_ranges,
                OPTIONAL_PREFETCH_MAX_BYTES,
            )
        } else {
            None
        };
        if let Some(plan) = prefetch_plan {
            let optional_hint = if job.optional_length < 0 {
                format!("[{0}..EOF)", plan.hint_start)
            } else {
                format!("[{0}..{1})", plan.hint_start, plan.hint_end)
            };
            println!(
                "[预取] {}：Optional {optional_hint}，预取 {} 块 / {} B",
                job.name,
                plan.positions.len(),
                plan.bytes
            );
            self.set_progress(Some(HydrationProgress {
                name: job.name.clone(),
                done: (baseline_hydrated + required_delivered).min(file_size),
                total: file_size,
            }));
            let prefetch = self.fetch_block_range(
                host,
                job,
                &peer_file,
                &plan.positions,
                "预取",
                plan.bytes,
                file_size,
                baseline_hydrated,
                required_delivered,
            );
            prefetch_done = prefetch.delivered_bytes;
            delivered.extend(prefetch.delivered);
            match prefetch.outcome {
                RangeOutcome::Completed => {}
                RangeOutcome::Cancelled => {
                    if prefetch_done > 0 {
                        println!("[预取] {}：取消了（已预取 {prefetch_done} B）", job.name);
                    }
                }
                RangeOutcome::Failed(error) => {
                    println!("[预取] {}：失败，忽略（{error}）", job.name);
                }
                RangeOutcome::Quit => {
                    self.set_progress(None);
                    self.finish_hydration(host, &job.name, file_size, &delivered);
                    println!("[预取] {}：正在退出", job.name);
                    return Ok(());
                }
            }
        }

        self.set_progress(None);
        let complete = self.finish_hydration(host, &job.name, file_size, &delivered);
        let have = self.hydrated.get(&job.name).map_or(0, HydratedFile::bytes);
        let prefetch_note = if prefetch_done > 0 {
            format!("，预取 {prefetch_done} B")
        } else {
            String::new()
        };
        if required_reported >= required_total && complete {
            println!(
                "[水合] {} 完成（{required_reported}/{required_total} B{prefetch_note}）",
                job.name
            );
            self.pin_hydrate_requested.remove(&job.name);
            self.user_release_pending.remove(&job.name);
            host.clear_unpinned(&job.name);
        } else if required_reported >= required_total {
            println!(
                "[水合] {} 本次区间完成（{required_reported}/{required_total} B{prefetch_note}），文件仍部分水合（{have}/{file_size} B）",
                job.name
            );
        } else {
            println!(
                "[水合] {} 本次交付 {required_reported}/{required_total} B{prefetch_note}，文件仍部分水合（{have}/{file_size} B）",
                job.name
            );
        }
        Ok(())
    }

    /// 拉取一组块并交付给宿主；required 和 Optional 预取两个阶段共用。
    ///
    /// 返回实际交付的区间/字节数和阶段结果；`host.fail`、账本收尾由 `serve_fetch` 决定，
    /// 这样预取失败可以只是放弃预取，不会把已经成功的 required 读取判成失败。
    #[allow(clippy::too_many_arguments)]
    fn fetch_block_range(
        &mut self,
        host: &mut dyn PlaceholderHost,
        job: &FetchJob,
        peer_file: &FileInfo,
        block_positions: &[usize],
        label: &str,
        total: i64,
        file_size: i64,
        file_baseline: i64,
        file_done_before: i64,
    ) -> RangeFetch {
        let mut delivered: Vec<(i64, i64)> = Vec::new();
        let mut delivered_bytes: i64 = 0;
        if block_positions.is_empty() {
            return RangeFetch {
                delivered,
                delivered_bytes,
                outcome: RangeOutcome::Completed,
            };
        }

        let heartbeat = self.fetch_heartbeat;
        let mut last_report = Instant::now();
        let mut next_send = 0usize;
        let mut next_transfer = 0usize;
        let mut in_flight_bytes: i64 = 0;
        let mut outstanding: HashMap<i32, usize> = HashMap::new();
        let mut received: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut ready_buf: Vec<u8> = Vec::with_capacity(FETCH_TRANSFER_CHUNK);
        let mut ready_offset: i64 = 0;

        macro_rules! fail_phase {
            ($($arg:tt)*) => {{
                return RangeFetch {
                    delivered,
                    delivered_bytes,
                    outcome: RangeOutcome::Failed(format!($($arg)*)),
                };
            }};
        }
        // 把已经攒好的连续数据交付给 Windows，并更新进度。
        macro_rules! flush_ready {
            () => {{
                if !ready_buf.is_empty() {
                    let offset = ready_offset;
                    let len = ready_buf.len() as i64;
                    host.transfer(job, offset, &ready_buf);
                    delivered.push((offset.max(0), (offset + len).min(file_size)));
                    delivered_bytes += len;
                    host.progress(job, total, delivered_bytes.min(total));
                    self.set_progress(Some(HydrationProgress {
                        name: job.name.clone(),
                        done: (file_baseline + file_done_before + delivered_bytes).min(file_size),
                        total: file_size,
                    }));
                    ready_buf.clear();
                }
            }};
        }

        loop {
            if self.quit_requested() {
                return RangeFetch {
                    delivered,
                    delivered_bytes,
                    outcome: RangeOutcome::Quit,
                };
            }
            if host.is_cancelled(job) {
                return RangeFetch {
                    delivered,
                    delivered_bytes,
                    outcome: RangeOutcome::Cancelled,
                };
            }

            // 维持窗口：在途数量 / 字节没到上限就继续发下一块。
            while next_send < block_positions.len() && outstanding.len() < BLOCK_PIPELINE_DEPTH {
                let position = block_positions[next_send];
                let block = &peer_file.blocks[position];
                let block_bytes = i64::from(block.size);
                if in_flight_bytes > 0 && in_flight_bytes + block_bytes > BLOCK_PIPELINE_BYTES {
                    break;
                }
                let id = self.next_request_id;
                self.next_request_id = self.next_request_id.wrapping_add(1);
                let request = Request {
                    id,
                    folder: self.folder_id.clone(),
                    name: job.name.clone(),
                    offset: block.offset,
                    size: block.size,
                    hash: block.hash.clone(),
                    from_temporary: false,
                    block_no: i32::try_from(position).unwrap_or(0),
                };
                if let Err(e) = self
                    .conn
                    .write_frame(MessageType::Request, &request.encode_to_vec())
                {
                    fail_phase!("取块失败 {e}");
                }
                outstanding.insert(id, position);
                in_flight_bytes += block_bytes;
                next_send += 1;
            }

            if last_report.elapsed() >= heartbeat {
                let done = delivered_bytes.min(total);
                host.progress(job, total, done);
                println!("[{label}] {}：仍在等块（{done}/{total} B，心跳）", job.name);
                last_report = Instant::now();
            }

            let frame = match self.conn.read_frame() {
                Ok(frame) => frame,
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(e) => fail_phase!("取块失败 {e}"),
            };

            match frame.message_type {
                MessageType::Response => {
                    let response = match Response::decode(frame.payload.as_slice()) {
                        Ok(response) => response,
                        Err(e) => fail_phase!("取块失败 {e}"),
                    };
                    let Some(position) = outstanding.remove(&response.id) else {
                        // 可能是已取消/失败的那次请求留下的响应。
                        continue;
                    };
                    in_flight_bytes -= i64::from(peer_file.blocks[position].size);
                    if response.code != ErrorCode::NoError as i32 {
                        fail_phase!(
                            "对端拒绝请求 {}：错误码 {}",
                            response.id,
                            response.code
                        );
                    }
                    let block = &peer_file.blocks[position];
                    let digest: [u8; 32] = Sha256::digest(&response.data).into();
                    if response.data.len() != block.size as usize
                        || digest.as_slice() != block.hash.as_slice()
                    {
                        fail_phase!("块 {position} 校验不过");
                    }
                    received.insert(position, response.data);

                    let mut flushed = false;
                    // 按文件顺序把已到的连续块攒进 ready_buf；到阈值就交付。
                    while next_transfer < block_positions.len() {
                        let position = block_positions[next_transfer];
                        let Some(data) = received.remove(&position) else {
                            break;
                        };
                        let block = &peer_file.blocks[position];
                        if !ready_buf.is_empty()
                            && block.offset != ready_offset + ready_buf.len() as i64
                        {
                            flush_ready!();
                            flushed = true;
                        }
                        if ready_buf.is_empty() {
                            ready_offset = block.offset;
                        }
                        ready_buf.extend_from_slice(&data);
                        next_transfer += 1;
                        if ready_buf.len() >= FETCH_TRANSFER_CHUNK {
                            flush_ready!();
                            flushed = true;
                        }
                    }

                    if next_transfer == block_positions.len()
                        && outstanding.is_empty()
                        && received.is_empty()
                    {
                        flush_ready!();
                        break;
                    }
                    if flushed {
                        last_report = Instant::now();
                    }
                }
                MessageType::Request => {
                    if self.pause_requested() {
                        self.paused_frames.push_back(frame);
                        continue;
                    }
                    if let Err(e) = self.serve_request_mount(&frame.payload, host) {
                        fail_phase!("取块失败 {e}");
                    }
                }
                MessageType::Index | MessageType::IndexUpdate => {
                    if self.pause_requested() {
                        self.paused_frames.push_back(frame);
                        continue;
                    }
                    if let Err(e) = self.handle(&frame) {
                        fail_phase!("取块失败 {e}");
                    }
                }
                MessageType::Ping => {
                    if let Err(e) = self
                        .conn
                        .write_frame(MessageType::Ping, &Ping {}.encode_to_vec())
                    {
                        fail_phase!("取块失败 {e}");
                    }
                }
                MessageType::Close => {
                    fail_phase!("对端在等回答时关闭了连接");
                }
                _ => {}
            }
        }

        RangeFetch {
            delivered,
            delivered_bytes,
            outcome: RangeOutcome::Completed,
        }
    }

    /// 一次水合结束（成功/取消/失败）后更新账本：
    ///
    /// 优先用 Windows 的 `CF_PLACEHOLDER_RANGE_INFO_ONDISK` 实际区间重建该文件的账本——Progressive
    /// 后台预取多交付的块不一定被平台持久化，按交付块累加会虚高。查询不可用/失败时（测试宿主、
    /// 非 CFAPI）退回按交付区间累加。
    fn finish_hydration(
        &mut self,
        host: &dyn PlaceholderHost,
        name: &str,
        file_size: i64,
        delivered: &[(i64, i64)],
    ) -> bool {
        let Some(ranges) = host.on_disk_ranges(name) else {
            return self.record_hydration(name, file_size, delivered);
        };
        let now = now_millis();
        let size = file_size.max(0);
        let mut entry = HydratedFile::empty(size, now);
        for (start, end) in ranges {
            entry.add(start, end);
        }
        let complete = entry.is_complete();
        if entry.bytes() == 0 && !complete {
            self.hydrated.remove(name);
        } else {
            self.hydrated.insert(name.to_owned(), entry);
        }
        complete
    }

    /// 把本次实际交付的区间记进水合账本；返回文件是否已经完整水合。
    fn record_hydration(&mut self, name: &str, file_size: i64, delivered: &[(i64, i64)]) -> bool {
        let now = now_millis();
        let file_size = file_size.max(0);
        let entry = self
            .hydrated
            .entry(name.to_owned())
            .or_insert_with(|| HydratedFile::empty(file_size, now));
        if entry.size != file_size {
            *entry = HydratedFile::empty(file_size, now);
        }
        entry.at = now;
        for &(start, end) in delivered {
            entry.add(start, end);
        }
        let complete = entry.is_complete();
        let empty = entry.bytes() == 0 && !complete;
        if empty {
            self.hydrated.remove(name);
        }
        complete
    }

    /// 文件删掉 / 换版本：把它从水合账本以及水合相关的请求、重试记录里清掉。
    fn forget_hydration(&mut self, name: &str) {
        self.hydrated.remove(name);
        self.evict_retry.remove(name);
        self.pin_hydrate_requested.remove(name);
        self.user_release_pending.remove(name);
        self.last_required_large.remove(name);
    }

    /// 「始终保留在此设备上」点了之后：PINNED 的占位符要把内容拉下来。
    /// Windows 只设 PINNED 属性，不会自己去读 —— 按文档这步得 provider 做。
    fn hydrate_pinned(&mut self, host: &mut dyn PlaceholderHost) -> Result<(), FolderError> {
        let entries = self.store.all_local()?;
        for file in entries {
            if file.deleted || file.r#type == FileInfoType::Directory as i32 {
                continue;
            }
            if host.is_hydrated(&file.name) || !host.is_pinned(&file.name) {
                continue;
            }
            if self.pin_hydrate_requested.contains(&file.name) {
                continue;
            }
            match host.hydrate(&file.name) {
                Ok(()) => {
                    self.pin_hydrate_requested.insert(file.name.clone());
                    println!("[水合] {}：已固定（始终保留），主动拉内容", file.name);
                }
                Err(e) => println!("[水合] {}：已固定但主动水合失败：{e}", file.name),
            }
        }
        Ok(())
    }

    /// 本地占位符改名/移动对账。
    ///
    /// Windows 在占位符改名后不会自动改 FileIdentity 里存的旧相对路径；扫描如果把新名字
    /// 当成新文件去读内容，未完整水合的占位符会触发 `FETCH_DATA`，而引擎线程正卡在扫描里，
    /// 形成自锁。这里先用 FileIdentity 找到旧名字，把本地索引、水合账本和辅助状态迁到新名字，
    /// 再生成「旧名删除 + 新名新增」两条本地变更交给同步；整个过程不读取占位符内容。
    fn reconcile_placeholder_renames(
        &mut self,
        host: &dyn PlaceholderHost,
    ) -> Result<Vec<FileInfo>, FolderError> {
        let mut changes = Vec::new();
        for name in scan::list_file_names(&self.root)? {
            if self.store.local(&name)?.is_some_and(|entry| !entry.deleted) {
                continue;
            }
            let Some((identity, _hydrated)) = host.placeholder_info(&name) else {
                continue;
            };
            if identity.is_empty() || identity == name {
                continue;
            }
            let Some(old) = self.store.local(&identity)? else {
                continue;
            };
            if old.deleted || old.r#type == FileInfoType::Directory as i32 {
                continue;
            }
            // 旧路径还在：更像是复制了一份占位符，不是改名。
            if self.local_path(&identity)?.exists() {
                continue;
            }

            let path = self.local_path(&name)?;
            if let Err(e) = host.update_placeholder_identity(&name) {
                println!("[改名] {identity} → {name}：更新 FileIdentity 失败（继续）：{e}");
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let (modified_s, modified_ns) =
                scan::split_time(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            let mut version = old
                .version
                .as_ref()
                .map(VersionVector::from_proto)
                .unwrap_or_default();
            version.bump(self.own.short_id());
            let version = version.to_proto();

            // 新名字：复用旧条目的块列表，不读占位符内容；版本推进一次。
            let mut new_file = old.clone();
            new_file.name = name.clone();
            new_file.modified_s = modified_s;
            new_file.modified_ns = modified_ns;
            new_file.modified_by = self.own.short_id();
            new_file.sequence = self.store.next_sequence()?;
            new_file.version = Some(version.clone());
            new_file.deleted = false;
            new_file.previous_blocks_hash = Vec::new();
            self.store.put_local(&new_file)?;

            // 旧名字：发一条删除。
            let deleted = FileInfo {
                name: identity.clone(),
                r#type: old.r#type,
                deleted: true,
                modified_s,
                modified_by: self.own.short_id(),
                version: Some(version),
                sequence: self.store.next_sequence()?,
                no_permissions: true,
                permissions: 0,
                ..Default::default()
            };
            self.store.put_local(&deleted)?;

            // 账本和辅助状态跟着文件改名。
            if let Some(entry) = self.hydrated.remove(&identity) {
                self.hydrated.insert(name.clone(), entry);
            }
            self.rename_aux_state(&identity, &name);

            // 对端索引还没确认改名之前，先给新名字一个 peer 别名，
            // 这样改名后立刻读取缺失区间也能按旧块列表取数。
            if self.store.peer(&name)?.is_none() {
                if let Some(mut peer_old) = self.store.peer(&identity)? {
                    peer_old.name = name.clone();
                    self.store.put_peer(&peer_old)?;
                }
            }

            println!("[改名] {identity} → {name}");
            changes.push(new_file);
            changes.push(deleted);
        }
        changes.sort_by_key(|f| f.sequence);
        Ok(changes)
    }

    /// 改名/移动后把按名字记的辅助状态一起迁过去。
    fn rename_aux_state(&mut self, from: &str, to: &str) {
        if let Some(v) = self.evict_retry.remove(from) {
            self.evict_retry.insert(to.to_owned(), v);
        }
        if self.pin_hydrate_requested.remove(from) {
            self.pin_hydrate_requested.insert(to.to_owned());
        }
        if self.user_release_pending.remove(from) {
            self.user_release_pending.insert(to.to_owned());
        }
        if self.replace_restore_pin.remove(from) {
            self.replace_restore_pin.insert(to.to_owned());
        }
        if self.replace_in_flight.remove(from) {
            self.replace_in_flight.insert(to.to_owned());
        }
    }

    /// 启动时把「本地产生、还没纳管」的文件列入待纳管；等对端确认版本后再处理。
    fn seed_manage_pending(&mut self, host: &dyn PlaceholderHost) -> Result<(), FolderError> {
        if !self.placeholder {
            return Ok(());
        }
        for file in self.store.all_local()? {
            if file.deleted
                || file.r#type == FileInfoType::Directory as i32
                || file.sequence <= 0
            {
                continue;
            }
            // 已经是占位符且对端版本一致：已经纳管并且 in-sync，不用再动。
            let already_managed =
                host.placeholder_info(&file.name).is_some() && self.eviction_proof(&file.name)?;
            if !already_managed {
                self.manage_pending.insert(file.name);
            }
        }
        if !self.manage_pending.is_empty() {
            self.manage_check = true;
        }
        Ok(())
    }

    /// 处理待纳管文件：只有对端确认了本地版本（`eviction_proof` 同时核对块哈希和磁盘 mtime）
    /// 之后，才把本地新文件转成已水合占位符、或把本地修改过的占位符标回 in-sync。
    ///
    /// 这里**只转占位符，不脱水**：内容仍在本地；之后由用户「释放空间」或显式缓存上限决定释放。
    fn process_manage_pending(&mut self, host: &dyn PlaceholderHost) -> Result<(), FolderError> {
        if !self.placeholder || self.manage_pending.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let names: Vec<String> = self.manage_pending.iter().cloned().collect();
        for name in names {
            if self.manage_retry.get(&name).is_some_and(|until| *until > now) {
                continue;
            }
            let Some(local) = self.store.local(&name)? else {
                self.manage_pending.remove(&name);
                self.manage_retry.remove(&name);
                continue;
            };
            if local.deleted
                || local.r#type == FileInfoType::Directory as i32
                || local.sequence <= 0
            {
                self.manage_pending.remove(&name);
                self.manage_retry.remove(&name);
                continue;
            }
            // 对端还没确认这个版本，或者磁盘上的内容又变了：等下一轮。
            if !self.eviction_proof(&name)? {
                continue;
            }
            let is_placeholder = host.placeholder_info(&name).is_some();
            match host.adopt_after_upload(&name) {
                Ok(false) => {
                    self.manage_pending.remove(&name);
                    self.manage_retry.remove(&name);
                }
                Ok(true) => {
                    if is_placeholder {
                        // 本地修改过的占位符：标回 in-sync；部分水合账本保持不动。
                        if host.is_hydrated(&name) && !self.hydrated.contains_key(&name) {
                            self.hydrated.insert(
                                name.clone(),
                                HydratedFile::full(local.size.max(0), now_millis()),
                            );
                        }
                        println!("[纳管] {name}：对端版本已确认，占位符已标回 in-sync");
                    } else {
                        self.hydrated.insert(
                            name.clone(),
                            HydratedFile::full(local.size.max(0), now_millis()),
                        );
                        println!(
                            "[纳管] {name}：上传完成，转为已水合占位符（内容保留，可选择性释放）"
                        );
                    }
                    self.manage_pending.remove(&name);
                    self.manage_retry.remove(&name);
                }
                Err(e) => {
                    self.manage_retry
                        .insert(name.clone(), now + Duration::from_secs(2));
                    println!("[纳管] {name} 失败（2 秒后重试）：{e}");
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ 缓存 / 释放

    /// 启动对账：清掉上次崩溃留下的临时文件，按磁盘上的实际属性和区间重建缓存账本。
    ///
    /// 完整水合（含普通非占位符文件）按 `is_hydrated` 记整文件；仍是占位符但已有一部分
    /// 数据落盘的，向宿主查询磁盘上的区间并合并进账本（Progressive 策略下重启后靠它
    /// 恢复部分水合状态）。查不到区间的文件按未水合处理。
    fn reconcile_startup(&mut self, host: &dyn PlaceholderHost) {
        self.cleanup_temp_files();
        let now = now_millis();
        let mut hydrated: HashMap<String, HydratedFile> = HashMap::new();
        let mut partial = 0usize;
        match self.store.all_local() {
            Ok(entries) => {
                for file in entries {
                    if file.deleted || file.r#type == FileInfoType::Directory as i32 {
                        continue;
                    }
                    let size = file.size.max(0);
                    if host.is_hydrated(&file.name) {
                        hydrated.insert(file.name.clone(), HydratedFile::full(size, now));
                        continue;
                    }
                    let Some(ranges) = host.on_disk_ranges(&file.name) else {
                        continue;
                    };
                    let mut entry = HydratedFile::empty(size, now);
                    for (start, end) in ranges {
                        entry.add(start, end);
                    }
                    if entry.bytes() > 0 {
                        if !entry.is_complete() {
                            partial += 1;
                        }
                        hydrated.insert(file.name.clone(), entry);
                    }
                }
            }
            Err(e) => println!("[对账] 读本地索引失败：{e}"),
        }
        let bytes: i64 = hydrated.values().map(HydratedFile::bytes).sum();
        if !hydrated.is_empty() {
            println!(
                "[对账] 启动时恢复 {} 个文件的水合账本（部分水合 {partial} 个，共 {bytes} B）",
                hydrated.len()
            );
        }
        self.hydrated = hydrated;
    }

    /// 清掉上次崩溃留下的 `.stc-tmp` 临时文件。
    fn cleanup_temp_files(&self) {
        fn walk(dir: &Path) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    walk(&path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("stc-tmp") {
                    let _ = std::fs::remove_file(&path);
                    println!("[对账] 删掉上次留下的临时文件 {}", path.display());
                }
            }
        }
        walk(&self.root);
    }

    /// 平台（资源管理器「释放空间」）或用户把文件脱水了：从缓存账本里划掉。
    fn apply_dehydrated(&mut self, host: &mut dyn PlaceholderHost) -> Result<(), FolderError> {
        for name in host.take_dehydrated() {
            self.hydrated.remove(&name);
            println!("[释放] {name} 已脱水");
        }
        Ok(())
    }

    /// 缓存超过上限时，从最久没水合的开始，把「证明可以安全放掉」的文件脱水。
    fn evict_if_needed(
        &mut self,
        host: &mut dyn PlaceholderHost,
        check_unpinned: bool,
    ) -> Result<(), FolderError> {

        let mut used = self.hydrated_bytes();
        let over_limit = self.cache_limit > 0 && used > self.cache_limit;

        let mut candidates: Vec<(String, i64)> = self
            .hydrated
            .iter()
            .map(|(name, entry)| (name.clone(), entry.at))
            .collect();
        candidates.sort_by_key(|(_, at)| *at);

        let now = Instant::now();
        for (name, _) in candidates {
            // 两个来源：缓存超限（最久没水合的先），或用户点了「释放空间」
            // （Windows 只把文件设成 UNPINNED，脱水得由我们来做）。
            // watcher 那一轮看到 UNPINNED 就记下来；以后每轮都记得它（重试）。
            if check_unpinned && host.is_unpinned(&name) {
                self.user_release_pending.insert(name.clone());
            }
            let user_release = self.user_release_pending.contains(&name);
            let need_evict = user_release || (over_limit && used > self.cache_limit);
            if !need_evict {
                continue;
            }
            if self.evict_retry.get(&name).is_some_and(|until| *until > now) {
                continue;
            }
            if host.is_pinned(&name) {
                self.evict_retry
                    .insert(name.clone(), now + Duration::from_secs(10));
                println!("[缓存] {name} 已固定（始终保留），跳过驱逐");
                continue;
            }
            if !self.eviction_proof(&name)? {
                self.evict_retry
                    .insert(name.clone(), now + Duration::from_secs(10));
                println!("[缓存] {name} 证明不过，不能放");
                continue;
            }
            match host.dehydrate(&name) {
                Ok(()) => {
                    if let Some(entry) = self.hydrated.remove(&name) {
                        used -= entry.bytes();
                    }
                    self.evict_retry.remove(&name);
                    self.user_release_pending.remove(&name);
                    self.report.evicted += 1;
                    println!("[缓存] 驱逐 {name}（缓存 {used} 字节 / 上限 {}）", self.cache_limit);
                }
                Err(e) => {
                    self.evict_retry
                        .insert(name.clone(), now + Duration::from_secs(2));
                    println!("[缓存] 驱逐 {name} 失败：{e}");
                }
            }
        }
        Ok(())
    }

    /// 驱逐证明：对端和我们持有完全相同的块哈希，而且磁盘上的大小/修改时间没变过。
    fn eviction_proof(&self, name: &str) -> Result<bool, FolderError> {
        let Some(local) = self.store.local(name)? else {
            return Ok(false);
        };
        if local.deleted || local.invalid {
            return Ok(false);
        }
        let Some(peer) = self.store.peer(name)? else {
            return Ok(false);
        };
        if peer.deleted || peer.invalid {
            return Ok(false);
        }
        if version_of(&local).compare(&version_of(&peer)) != VersionOrder::Equal {
            return Ok(false);
        }
        if local.size != peer.size || local.blocks_hash != peer.blocks_hash {
            return Ok(false);
        }
        if local.modified_s != peer.modified_s || local.modified_ns != peer.modified_ns {
            return Ok(false);
        }
        if local.blocks.len() != peer.blocks.len() {
            return Ok(false);
        }
        for (a, b) in local.blocks.iter().zip(peer.blocks.iter()) {
            if a.hash != b.hash || a.offset != b.offset || a.size != b.size {
                return Ok(false);
            }
        }

        // 磁盘上还是我们以为的那一份：大小和 mtime 没变过。
        let path = self.local_path(name)?;
        let Ok(meta) = std::fs::metadata(&path) else {
            return Ok(false);
        };
        let (modified_s, modified_ns) = scan::split_time(
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        );
        Ok(meta.len() as i64 == local.size
            && modified_s == local.modified_s
            && modified_ns == local.modified_ns)
    }

    fn handle(&mut self, frame: &Frame) -> Result<(), FolderError> {
        match frame.message_type {
            MessageType::Index => {
                let index = Index::decode(frame.payload.as_slice())?;
                if index.folder != self.folder_id {
                    return Ok(());
                }
                println!("[对端索引] Index：{} 条，末序号 {}", index.files.len(), index.last_sequence);
                self.store.clear_peer()?;
                for file in &index.files {
                    self.store.put_peer(file)?;
                }
                self.consider(&index.files)?;
                self.manage_check = true;
            }
            MessageType::IndexUpdate => {
                let update = IndexUpdate::decode(frame.payload.as_slice())?;
                if update.folder != self.folder_id {
                    return Ok(());
                }
                println!(
                    "[对端索引] IndexUpdate：{} 条，{} → {}",
                    update.files.len(),
                    update.prev_sequence,
                    update.last_sequence
                );
                for file in &update.files {
                    self.store.put_peer(file)?;
                }
                self.consider(&update.files)?;
                self.manage_check = true;
            }
            MessageType::Request => self.serve_request(&frame.payload)?,
            MessageType::Ping => self.conn.write_frame(MessageType::Ping, &Ping {}.encode_to_vec())?,
            MessageType::Close => {
                println!("[结束] 对端关闭了连接");
                self.closing = true;
            }
            MessageType::Response => {
                // 没在等的话就当没看见（理论上不会发生）
            }
            _ => {}
        }
        Ok(())
    }

    /// 决定对端给的条目里哪些要拉。
    fn consider(&mut self, files: &[FileInfo]) -> Result<(), FolderError> {
        for file in files {
            if file.deleted {
                self.consider_deletion(file)?;
                continue;
            }
            if file.r#type == FileInfoType::Directory as i32 {
                self.take_directory(file)?;
                continue;
            }
            match self.decide(file)? {
                Decision::Nothing => {}
                Decision::Download => self.enqueue(file.clone()),
                Decision::Conflict => self.resolve_conflict(file)?,
            }
        }
        Ok(())
    }

    /// 并发版本（两边同时改了）：跟 Syncthing 一样——
    /// 修改时间较新的赢（相同再按版本向量比）。
    /// 赢的一方保留自己的版本（扫描时已经通告过）；输的一方把本地文件复制成
    /// 冲突副本，直接采用赢的版本（不合并版本向量）。
    ///
    /// 为什么赢家不能合并两边向量再通告：合并后的向量对输家来说是"严格更新"，
    /// 输家只会当普通新版本覆盖，不会把自己的版本留成冲突副本。Syncthing 的
    /// 冲突测试要求双方同时编辑后每边各有一个同名冲突副本，就靠这个顺序。
    fn resolve_conflict(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let Some(local) = self.store.local(&file.name)? else {
            self.enqueue(file.clone());
            return Ok(());
        };

        // 占位符模式下，本地这一版有没有完整内容？部分水合也不算 —— 只拿到一段时
        // 不能把它当成本地版本另存（复制半截文件；读缺失区间还会触发水合回调）。
        // 占位符不能 std::fs::copy（读它会触发水合 → 回调要引擎线程处理 → 卡死），
        // 也没有完整内容可保留 → 直接采用对端版本（入占位符队列 → 换占位符）。
        let local_has_content = !self.placeholder || self.is_fully_hydrated(&file.name);

        if local_has_content && wins_conflict(&local, file) {
            println!(
                "[冲突] {}：本地版本胜出（修改时间更新），保留本地版本（对端会把它那份留成冲突副本）",
                file.name
            );
        } else {
            if local_has_content {
                match self.make_conflict_copy(&file.name) {
                    Ok(Some(copy)) => println!("[冲突] {}：本地版本复制成 {copy}", file.name),
                    Ok(None) => println!("[冲突] {}：本地没有内容", file.name),
                    Err(e) => println!("[冲突] {}：副本写不出来（{e}）", file.name),
                }
            } else {
                println!(
                    "[冲突] {}：本地只是占位符（没有内容可另存），直接用对端版本",
                    file.name
                );
            }
            println!("[冲突] {}：采用对端的版本", file.name);
            self.enqueue(file.clone());
        }
        Ok(())
    }

    /// 发一条 IndexUpdate（本地序号已经分配好）。
    fn announce(&mut self, files: Vec<FileInfo>) -> Result<(), FolderError> {
        if files.is_empty() {
            return Ok(());
        }
        let last = files
            .iter()
            .map(|f| f.sequence)
            .max()
            .unwrap_or(self.last_sent);
        let update = IndexUpdate {
            folder: self.folder_id.clone(),
            files,
            last_sequence: last,
            prev_sequence: self.last_sent,
        };
        self.conn
            .write_frame(MessageType::IndexUpdate, &update.encode_to_vec())?;
        self.last_sent = last;
        self.report.updates_sent += 1;
        Ok(())
    }

    /// 对端的目录条目：建目录，记下来（序号 0）。
    fn take_directory(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let path = self.local_path(&file.name)?;
        std::fs::create_dir_all(&path)?;
        let mut record = file.clone();
        record.sequence = 0;
        self.store.put_local(&record)?;
        self.forget_hydration(&file.name);
        Ok(())
    }

    /// 决定要不要拉这个对端条目。
    fn decide(&self, file: &FileInfo) -> Result<Decision, FolderError> {
        let local = self.store.local(&file.name)?;
        let Some(local) = local else {
            return Ok(Decision::Download);
        };
        if local.deleted {
            // 本地删掉了：对端版本更新（或并发）时再拉回来；否则本地删除赢。
            return Ok(match version_of(file).compare(&version_of(&local)) {
                VersionOrder::Newer => Decision::Download,
                VersionOrder::Equal | VersionOrder::Older => Decision::Nothing,
                VersionOrder::Concurrent => Decision::Conflict,
            });
        }
        let local_version = local
            .version
            .as_ref()
            .map(VersionVector::from_proto)
            .unwrap_or_default();
        let remote_version = file
            .version
            .as_ref()
            .map(VersionVector::from_proto)
            .unwrap_or_default();
        Ok(match remote_version.compare(&local_version) {
            VersionOrder::Newer => Decision::Download,
            VersionOrder::Equal | VersionOrder::Older => Decision::Nothing,
            VersionOrder::Concurrent => Decision::Conflict,
        })
    }

    /// 把本地这一版复制成冲突副本，不动原文件。
    ///
    /// 名字同 Syncthing：`stem.sync-conflict-yyyyMMdd-HHmmss-设备.ext`。
    /// 复制而不是改名：改名的话在下载对端版本之前原名字是空的。
    fn make_conflict_copy(&self, name: &str) -> Result<Option<String>, FolderError> {
        let path = self.local_path(name)?;
        if !path.is_file() {
            return Ok(None);
        }

        let modified = std::fs::metadata(&path)?
            .modified()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let stamp = format_stamp(modified);

        let slash = name.rfind('/').map_or(0, |i| i + 1);
        let dot = name.rfind('.').filter(|&i| i >= slash).unwrap_or(name.len());
        let (stem, ext) = name.split_at(dot);
        let tag = self.own.short();

        for attempt in 0..4 {
            let candidate = if attempt == 0 {
                format!("{stem}.sync-conflict-{stamp}-{tag}{ext}")
            } else {
                format!("{stem}.sync-conflict-{stamp}-{tag}-{attempt}{ext}")
            };
            let target = self.local_path(&candidate)?;
            if target.exists() {
                if attempt == 0 {
                    return Ok(Some(candidate));
                }
                continue;
            }
            if std::fs::copy(&path, &target).is_ok() {
                return Ok(Some(candidate));
            }
        }

        Err(FolderError::Data(format!("冲突副本写不出来：{name}")))
    }

    /// 对端的删除：跟 Syncthing 一样，修改胜过删除。
    /// 本地版本更新 → 留着（对端会因我们的通告复活它）；并发 → 按胜负规则；
    /// 对端删的版本更新 → 真删。
    fn consider_deletion(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let Some(local) = self.store.local(&file.name)? else {
            return Ok(());
        };
        if local.deleted {
            return Ok(());
        }

        match version_of(file).compare(&version_of(&local)) {
            VersionOrder::Older => {}
            VersionOrder::Equal | VersionOrder::Newer => self.apply_deletion(file)?,
            VersionOrder::Concurrent => {
                if wins_conflict(&local, file) {
                    let merged = merge_versions(local.version.as_ref(), file.version.as_ref());
                    let mut updated = local.clone();
                    updated.version = Some(merged);
                    updated.sequence = self.store.next_sequence()?;
                    self.store.put_local(&updated)?;
                    println!(
                        "[冲突] {}：本地版本胜出（对端删了它），合并版本向量并通告",
                        file.name
                    );
                    self.announce(vec![updated])?;
                } else {
                    if let Ok(Some(copy)) = self.make_conflict_copy(&file.name) {
                        println!(
                            "[冲突] {}：对端的删除胜出，本地版本复制成 {copy}",
                            file.name
                        );
                    }
                    self.apply_deletion(file)?;
                }
            }
        }
        Ok(())
    }

    fn apply_deletion(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let Some(local) = self.store.local(&file.name)? else {
            return Ok(());
        };
        if local.deleted {
            return Ok(());
        }
        let path = self.local_path(&file.name)?;
        if local.r#type == FileInfoType::Directory as i32 {
            let _ = std::fs::remove_dir(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
        let mut record = file.clone();
        record.sequence = 0;
        self.store.put_local(&record)?;
        self.forget_hydration(&file.name);
        Ok(())
    }

    fn drain_queue(&mut self) -> Result<(), FolderError> {
        while let Some(file) = self.queue.pop_front() {
            if matches!(self.decide(&file)?, Decision::Nothing) {
                continue;
            }
            match self.download(&file) {
                Ok(()) => {
                    self.report.downloaded += 1;
                    println!("[下载] {}", file.name);
                }
                Err(e) => println!("[下载失败] {}：{e}", file.name),
            }
        }
        Ok(())
    }

    fn download(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        // 流式写盘按文件顺序写块，块列表必须连续覆盖整个文件。
        let mut expected_offset: i64 = 0;
        for (position, block) in file.blocks.iter().enumerate() {
            if block.offset != expected_offset || block.size < 0 {
                return Err(FolderError::Data(format!(
                    "{} 的块 {position}：偏移 {}、大小 {} 不连续",
                    file.name, block.offset, block.size
                )));
            }
            expected_offset = expected_offset
                .checked_add(i64::from(block.size))
                .ok_or_else(|| FolderError::Data(format!("{} 的块大小溢出", file.name)))?;
        }
        if expected_offset != file.size {
            return Err(FolderError::Data(format!(
                "{} 的块总大小 {expected_offset} 与文件大小 {} 不一致",
                file.name, file.size
            )));
        }

        let (target, temp) = self.prepare_temp(file)?;
        if let Err(e) = self.download_into(file, &temp) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        if let Err(e) = self.finish_download(file, &target, &temp) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        Ok(())
    }

    /// 准备目标路径和同目录下的 `.stc-tmp` 临时文件路径。
    fn prepare_temp(&self, file: &FileInfo) -> Result<(PathBuf, PathBuf), FolderError> {
        let target = self.local_path(&file.name)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut temp_name = target
            .file_name()
            .ok_or_else(|| FolderError::BadPath(file.name.clone()))?
            .to_os_string();
        temp_name.push(".stc-tmp");
        let temp = target.with_file_name(temp_name);
        Ok((target, temp))
    }

    fn download_into(&mut self, file: &FileInfo, temp: &Path) -> Result<(), FolderError> {
        let mut out = File::create(temp)?;
        self.download_blocks(file, &mut out)?;
        out.flush()?;
        Ok(())
    }

    /// 用流水线把文件的所有块要回来，按文件顺序写进 `out`。
    ///
    /// 窗口同时限制「在途请求 + 已收到还没写盘的块」的数量和字节数：对端乱序回复时
    /// 也不会把整文件都攒在内存里，峰值受窗口上限约束。
    fn download_blocks(&mut self, file: &FileInfo, out: &mut File) -> Result<(), FolderError> {
        let mut next_send = 0usize;
        let mut next_write = 0usize;
        let mut pending_bytes: i64 = 0;
        let mut outstanding: HashMap<i32, usize> = HashMap::new();
        let mut received: HashMap<usize, Vec<u8>> = HashMap::new();

        loop {
            while next_send < file.blocks.len()
                && outstanding.len() + received.len() < BLOCK_PIPELINE_DEPTH
            {
                let block = &file.blocks[next_send];
                let block_bytes = i64::from(block.size);
                if pending_bytes > 0 && pending_bytes + block_bytes > BLOCK_PIPELINE_BYTES {
                    break;
                }
                let id = self.next_request_id;
                self.next_request_id = self.next_request_id.wrapping_add(1);
                let request = Request {
                    id,
                    folder: self.folder_id.clone(),
                    name: file.name.clone(),
                    offset: block.offset,
                    size: block.size,
                    hash: block.hash.clone(),
                    from_temporary: false,
                    block_no: i32::try_from(next_send).unwrap_or(0),
                };
                self.conn
                    .write_frame(MessageType::Request, &request.encode_to_vec())?;
                outstanding.insert(id, next_send);
                pending_bytes += block_bytes;
                next_send += 1;
            }

            if next_write == file.blocks.len() && outstanding.is_empty() && received.is_empty() {
                debug_assert_eq!(pending_bytes, 0);
                return Ok(());
            }

            let frame = match self.conn.read_frame() {
                Ok(frame) => frame,
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            match frame.message_type {
                MessageType::Response => {
                    let response = Response::decode(frame.payload.as_slice())?;
                    let Some(position) = outstanding.remove(&response.id) else {
                        // 可能是之前失败/超时请求留下的响应。
                        continue;
                    };
                    if response.code != ErrorCode::NoError as i32 {
                        return Err(FolderError::Data(format!(
                            "对端拒绝请求 {}：错误码 {}",
                            response.id, response.code
                        )));
                    }
                    let block = &file.blocks[position];
                    if response.data.len() != block.size as usize {
                        return Err(FolderError::Data(format!(
                            "{} 的块 {position}：{} 字节，应为 {}",
                            file.name,
                            response.data.len(),
                            block.size
                        )));
                    }
                    let digest: [u8; 32] = Sha256::digest(&response.data).into();
                    if digest.as_slice() != block.hash.as_slice() {
                        return Err(FolderError::Data(format!(
                            "{} 的块 {position} 哈希不对",
                            file.name
                        )));
                    }
                    received.insert(position, response.data);

                    // 按文件顺序把连续到手的块写进临时文件，立刻释放内存。
                    while let Some(data) = received.remove(&next_write) {
                        out.write_all(&data)?;
                        pending_bytes -= data.len() as i64;
                        next_write += 1;
                    }
                }
                MessageType::Request => self.serve_request(&frame.payload)?,
                MessageType::Index | MessageType::IndexUpdate => self.handle(&frame)?,
                MessageType::Ping => {
                    self.conn
                        .write_frame(MessageType::Ping, &Ping {}.encode_to_vec())?;
                }
                MessageType::Close => {
                    return Err(FolderError::Other("对端在等回答时关闭了连接".to_owned()));
                }
                _ => {}
            }
        }
    }

    /// 临时文件写完后：设修改时间、原子改成目标名、更新本地索引。
    fn finish_download(
        &self,
        file: &FileInfo,
        target: &Path,
        temp: &Path,
    ) -> Result<(), FolderError> {
        let when = SystemTime::UNIX_EPOCH
            + Duration::new(
                u64::try_from(file.modified_s).unwrap_or(0),
                u32::try_from(file.modified_ns.max(0)).unwrap_or(0),
            );
        {
            let handle = std::fs::OpenOptions::new().write(true).open(temp)?;
            handle.set_modified(when)?;
        }

        std::fs::rename(temp, target)?;

        let meta = std::fs::metadata(target)?;
        let (modified_s, modified_ns) = scan::split_time(meta.modified().unwrap_or(when));
        let mut local = file.clone();
        local.sequence = 0;
        local.modified_s = modified_s;
        local.modified_ns = modified_ns;
        self.store.put_local(&local)?;
        Ok(())
    }

    fn serve_request(&mut self, payload: &[u8]) -> Result<(), FolderError> {
        let request = Request::decode(payload)?;
        self.serve_decoded_request(request)
    }

    /// 占位符模式下对端来要块：本地还没完整水合时绝不能读（读了会触发 `FETCH_DATA`，
    /// 引擎线程正卡在这里，会自锁）。回 NoSuchFile 让对端重试或走改名检测。
    fn serve_request_mount(
        &mut self,
        payload: &[u8],
        host: &dyn PlaceholderHost,
    ) -> Result<(), FolderError> {
        let request = Request::decode(payload)?;
        let unhydrated_placeholder = self.placeholder
            && !host.is_hydrated(&request.name)
            && host
                .placeholder_info(&request.name)
                .is_some_and(|(_, hydrated)| !hydrated);
        if unhydrated_placeholder {
            println!(
                "[服务] {}：本地还没有完整内容，暂不按块提供",
                request.name
            );
            let response = Response {
                id: request.id,
                data: Vec::new(),
                code: ErrorCode::NoSuchFile as i32,
            };
            self.conn
                .write_frame(MessageType::Response, &response.encode_to_vec())?;
            return Ok(());
        }
        self.serve_decoded_request(request)
    }

    fn serve_decoded_request(&mut self, request: Request) -> Result<(), FolderError> {
        let (data, code) = match self.read_block(&request) {
            Ok(bytes) => (bytes, ErrorCode::NoError),
            Err(_) => (Vec::new(), ErrorCode::NoSuchFile),
        };
        let response = Response {
            id: request.id,
            data,
            code: code as i32,
        };
        self.conn
            .write_frame(MessageType::Response, &response.encode_to_vec())?;
        self.report.served += 1;
        Ok(())
    }

    fn read_block(&self, request: &Request) -> Result<Vec<u8>, FolderError> {
        if request.folder != self.folder_id {
            return Err(FolderError::Other("别的文件夹的请求".to_owned()));
        }
        let path = self.local_path(&request.name)?;
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(u64::try_from(request.offset).unwrap_or(0)))?;
        let length = usize::try_from(request.size).unwrap_or(0);
        let mut buffer = vec![0u8; length];
        file.read_exact(&mut buffer)?;
        if !request.hash.is_empty() {
            let digest: [u8; 32] = Sha256::digest(&buffer).into();
            if digest.as_slice() != request.hash.as_slice() {
                return Err(FolderError::Data("块哈希不对".to_owned()));
            }
        }
        Ok(buffer)
    }

    /// 读超时的时候看一眼本地有没有新变化，有就发 IndexUpdate。
    fn tick(&mut self, host: Option<&dyn PlaceholderHost>) -> Result<(), FolderError> {
        let mut changed = match host {
            Some(host) => self.reconcile_placeholder_renames(host)?,
            None => Vec::new(),
        };
        let scanned = match host {
            Some(host) => scan::scan_with_skip_and_probe(
                &self.root,
                &self.store,
                self.own,
                &self.replace_in_flight,
                &|name| host.placeholder_info(name).map(|(_, hydrated)| hydrated),
            )?,
            None => scan::scan_with_skip(
                &self.root,
                &self.store,
                self.own,
                &self.replace_in_flight,
            )?,
        };
        changed.extend(scanned);
        changed.sort_by_key(|f| f.sequence);
        for file in &changed {
            if file.deleted {
                self.forget_hydration(&file.name);
                self.manage_pending.remove(&file.name);
                self.manage_retry.remove(&file.name);
            } else if self.placeholder && file.r#type != FileInfoType::Directory as i32 {
                // 本地新建/修改：等对端确认版本后纳管为已水合占位符（不自动释放）。
                self.manage_pending.insert(file.name.clone());
            }
        }
        if self.placeholder && !self.manage_pending.is_empty() {
            self.manage_check = true;
        }
        if changed.is_empty() {
            return Ok(());
        }
        let last = changed.last().map_or(self.last_sent, |f| f.sequence);
        let update = IndexUpdate {
            folder: self.folder_id.clone(),
            files: changed,
            last_sequence: last,
            prev_sequence: self.last_sent,
        };
        self.conn
            .write_frame(MessageType::IndexUpdate, &update.encode_to_vec())?;
        self.last_sent = last;
        self.report.updates_sent += 1;
        Ok(())
    }

    fn local_path(&self, name: &str) -> Result<PathBuf, FolderError> {
        if name.is_empty() || name.starts_with('/') || name.contains(':') {
            return Err(FolderError::BadPath(name.to_owned()));
        }
        let mut out = self.root.clone();
        for part in name.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(FolderError::BadPath(name.to_owned()));
            }
            out.push(part);
        }
        Ok(out)
    }
}
/// 对一个对端条目的判断。
enum Decision {
    Nothing,
    Download,
    Conflict,
}

/// `yyyyMMdd-HHmmss`（UTC），跟 Syncthing / 旧客户端一样。
fn format_stamp(time: SystemTime) -> String {
    let dt = time::OffsetDateTime::from(time);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}



/// 并发时谁赢：修改时间较新的赢；相同则按版本向量比（Syncthing 的 ConcurrentGreater）。
fn wins_conflict(a: &FileInfo, b: &FileInfo) -> bool {
    if a.invalid != b.invalid {
        return !a.invalid;
    }
    if a.modified_s != b.modified_s {
        return a.modified_s > b.modified_s;
    }
    if a.modified_ns != b.modified_ns {
        return a.modified_ns > b.modified_ns;
    }

    let va = a
        .version
        .as_ref()
        .map(VersionVector::from_proto)
        .unwrap_or_default();
    let vb = b
        .version
        .as_ref()
        .map(VersionVector::from_proto)
        .unwrap_or_default();
    let ids: std::collections::BTreeSet<u64> = va.iter().map(|(id, _)| id).chain(vb.iter().map(|(id, _)| id)).collect();
    for id in ids {
        let x = va.get(id);
        let y = vb.get(id);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 两个版本向量取并：每个设备的计数器取最大值。
fn merge_versions(a: Option<&Vector>, b: Option<&Vector>) -> Vector {
    let va = a.map(VersionVector::from_proto).unwrap_or_default();
    let vb = b.map(VersionVector::from_proto).unwrap_or_default();
    VersionVector::from_counters(va.iter().chain(vb.iter())).to_proto()
}
fn version_of(file: &FileInfo) -> VersionVector {
    file.version
        .as_ref()
        .map(VersionVector::from_proto)
        .unwrap_or_default()
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        HydratedFile, aligned_fetch_range, optional_prefetch_allowed, plan_optional_prefetch,
    };
    use stc_protocol::messages::BlockInfo;

    fn blocks(count: usize) -> Vec<BlockInfo> {
        (0..count)
            .map(|index| BlockInfo {
                hash: vec![index as u8; 32],
                offset: index as i64 * 131_072,
                size: 131_072,
            })
            .collect()
    }

    #[test]
    fn fetch_range_is_sector_aligned_and_clamped_to_file() {
        assert_eq!(aligned_fetch_range(0, 4096, 300_000), Some((0, 4096)));
        assert_eq!(aligned_fetch_range(5000, 10, 300_000), Some((4096, 8192)));
        assert_eq!(aligned_fetch_range(4096, 1, 300_000), Some((4096, 8192)));
        assert_eq!(
            aligned_fetch_range(299_000, 5000, 300_000),
            Some((294_912, 300_000))
        );
        assert_eq!(
            aligned_fetch_range(300_000, 4096, 300_000),
            Some((299_008, 300_000))
        );
        assert_eq!(aligned_fetch_range(303_104, 4096, 300_000), None);
        assert_eq!(aligned_fetch_range(0, 4096, 0), None);
    }

    #[test]
    fn hydrated_file_merges_overlapping_and_adjacent_ranges() {
        let mut file = HydratedFile::empty(1000, 1);
        file.add(300, 500);
        file.add(100, 300);
        file.add(450, 700);
        assert_eq!(file.ranges, vec![(100, 700)]);
        assert_eq!(file.bytes(), 600);
        assert!(!file.is_complete());

        file.add(0, 100);
        file.add(700, 1000);
        assert!(file.is_complete());
        assert_eq!(file.bytes(), 1000);
    }

    #[test]
    fn hydrated_file_clamps_and_ignores_empty_ranges() {
        let mut file = HydratedFile::empty(100, 1);
        file.add(-50, 20);
        file.add(80, 200);
        file.add(30, 30);
        assert_eq!(file.ranges, vec![(0, 20), (80, 100)]);
        assert_eq!(file.bytes(), 40);
        assert!(!file.is_complete());
    }

    #[test]
    fn empty_file_is_complete_with_zero_bytes() {
        let file = HydratedFile::full(0, 1);
        assert!(file.is_complete());
        assert_eq!(file.bytes(), 0);
    }

    #[test]
    fn optional_plan_takes_blocks_after_required_up_to_cap() {
        let blocks = blocks(64);
        let plan = plan_optional_prefetch(
            &blocks,
            &[0],
            4096,
            -1,
            64 * 131_072,
            &[],
            4 * 1024 * 1024,
        )
        .expect("应能预取");
        assert_eq!(plan.positions.len(), 32, "上限 4 MiB = 32 个 128 KiB 块");
        assert_eq!(plan.positions[0], 1);
        assert_eq!(plan.positions.last(), Some(&32));
        assert_eq!(plan.bytes, 4 * 1024 * 1024);
        assert_eq!(plan.hint_start, 4096);
        assert_eq!(plan.hint_end, 64 * 131_072);
    }

    #[test]
    fn optional_plan_skips_partial_block_beyond_hint_end() {
        let blocks = blocks(8);
        let plan = plan_optional_prefetch(&blocks, &[0], 4096, 299_000 - 4096, 8 * 131_072, &[], 4 * 1024 * 1024)
            .expect("应能预取");
        // block 1 = [131072, 262144) 完整落在 hint_end=299000 内；
        // block 2 = [262144, 393216) 越界，整块跳过。
        assert_eq!(plan.positions, vec![1]);
        assert_eq!(plan.bytes, 131_072);
        assert_eq!(plan.hint_end, 299_000);
    }

    #[test]
    fn optional_plan_skips_already_hydrated_blocks() {
        let blocks = blocks(8);
        let plan = plan_optional_prefetch(
            &blocks,
            &[0],
            4096,
            -1,
            8 * 131_072,
            &[(262_144, 393_216)],
            8 * 1024 * 1024,
        )
        .expect("应能预取");
        assert_eq!(plan.positions, vec![1, 3, 4, 5, 6, 7]);
        assert_eq!(plan.bytes, 6 * 131_072);
    }

    #[test]
    fn optional_plan_ignores_empty_or_already_required_range() {
        let blocks = blocks(8);
        assert!(
            plan_optional_prefetch(&blocks, &[0], 4096, 0, 8 * 131_072, &[], 4 * 1024 * 1024)
                .is_none(),
            "OptionalLength=0 表示没有提示"
        );
        assert!(
            plan_optional_prefetch(&blocks, &[0], 4096, 1000, 8 * 131_072, &[], 4 * 1024 * 1024)
                .is_none(),
            "提示范围落在 required 的整块内，没有可预取块"
        );
        assert!(
            plan_optional_prefetch(&blocks, &[0], 4096, -1, 8 * 131_072, &[], 100_000)
                .is_none(),
            "单块都放不进预算就不预取"
        );
    }

    #[test]
    fn optional_prefetch_only_for_small_required_ranges() {
        assert!(optional_prefetch_allowed(4096));
        assert!(optional_prefetch_allowed(128 * 1024));
        assert!(optional_prefetch_allowed(512 * 1024));
        assert!(!optional_prefetch_allowed(512 * 1024 + 1));
        assert!(
            !optional_prefetch_allowed(4 * 1024 * 1024),
            "大范围顺序读不预取，避免与已排队的 required 回调重叠"
        );
    }
}
