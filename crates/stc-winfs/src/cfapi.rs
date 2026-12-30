//! CFAPI（Windows Cloud Files）薄封装。
//!
//! 只做三件事：注册/连接同步根、建占位符、把水合数据交回 Windows。
//! 策略和时序照着微软文档，以及在旧客户端里踩过的坑：
//! - 占位符带 MARK_IN_SYNC 建，否则 Explorer 一直转圈；
//! - FETCH_DATA 回调里只把参数拷出来就返回，真正的取数在别的线程；
//! - CfExecute 的 ParamSize 是「ParamSize 字段 + 8 字节对齐的 union 成员」，
//!   不是 sizeof(CF_OPERATION_PARAMETERS)；
//! - 传数据前缓冲区要 4 KiB 对齐；0x8007018E 表示「这个范围已经填好了」，不算错。

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::{GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_MORE_DATA, ERROR_NOT_A_CLOUD_FILE, HANDLE, NTSTATUS,
};
use windows::Win32::Storage::CloudFilters::*;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO, FILE_READ_ATTRIBUTES,
};

use stc_folder::engine::{FetchJob, aligned_fetch_range};
use stc_protocol::messages::{FileInfo, FileInfoType};

/// 4 KiB —— CfAPI 要求传输的起点按扇区对齐；只有文件末尾那块可以例外。
const SECTOR: usize = 4096;

/// Windows 给我们的 ProviderId（随便挑的一个固定 GUID）。
const PROVIDER_ID: GUID = GUID {
    data1: 0x9d3f_6a1c,
    data2: 0x4b2a,
    data3: 0x4e5b,
    data4: [0x9a, 0x7c, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 回调线程 → 引擎线程的事件。
pub enum CallbackEvent {
    Fetch(FetchJob),
    Cancel { transfer_key: i64 },
    /// Windows 要释放这个占位符了（已经 ACK 过）。
    DehydrateRequested { name: String },
    /// 已经脱水完成。
    Dehydrated { name: String },
}

/// 已进回调、但引擎还没开始处理的 `FETCH_DATA`。排队期间也要报进度。
///
/// 同一个 `transfer_key` 会被 Windows 复用（例如后台预取取消后，重新打开文件又拿到同一个
/// key），所以待办按 `(transfer_key, 区间)` 记，取消也按区间判断，不能只记 key。
#[derive(Clone, Copy)]
struct PendingFetch {
    connection_key: i64,
    transfer_key: i64,
    total: i64,
}

/// 回调里能拿到的共享状态（注册时当 CallbackContext 传进去）。
pub struct CallbackState {
    sender: Mutex<Sender<CallbackEvent>>,
    /// transfer_key → 已被 Windows 取消的区间 `[start, end)`。
    cancelled: Mutex<HashMap<i64, Vec<(i64, i64)>>>,
    /// 引擎还没取走的 FETCH_DATA：`(transfer_key, start, end)` → 进度信息。
    pending: Mutex<HashMap<(i64, i64, i64), PendingFetch>>,
    /// 同步根在卷内的相对路径（小写，`\\...`），用来把 NormalizedPath 折回相对名。
    root_relative: String,
}

impl CallbackState {
    fn register_pending(&self, connection_key: i64, transfer_key: i64, start: i64, end: i64) {
        let total = end - start;
        if total <= 0 {
            return;
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(
                (transfer_key, start, end),
                PendingFetch {
                    connection_key,
                    transfer_key,
                    total,
                },
            );
        }
    }

    /// 引擎开始处理（或取消）这条水合：排队心跳不用再报了，交给引擎自己的心跳。
    pub fn clear_pending(&self, transfer_key: i64, start: i64, end: i64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&(transfer_key, start, end));
        }
    }

    /// 新的 FETCH_DATA 到来：同一 transfer_key 之前留下的取消记录如果与这次请求的区间重叠，
    /// 属于上一次操作（transfer_key 会被复用），不能用来取消这次请求；先清掉。
    fn clear_cancelled_overlapping(&self, transfer_key: i64, start: i64, end: i64) {
        if let Ok(mut map) = self.cancelled.lock() {
            let Some(ranges) = map.get_mut(&transfer_key) else {
                return;
            };
            ranges.retain(|&(s, e)| e <= start || s >= end);
            if ranges.is_empty() {
                map.remove(&transfer_key);
            }
        }
    }

    /// Windows 取消一段水合：可能等于原 Required 区间，也可能只是其中一部分。
    fn record_cancel(&self, transfer_key: i64, offset: i64, length: i64) {
        if length == 0 {
            return;
        }
        let end = if length < 0 {
            i64::MAX
        } else {
            offset.saturating_add(length)
        };
        if end <= offset {
            return;
        }
        if let Ok(mut map) = self.cancelled.lock() {
            map.entry(transfer_key).or_default().push((offset, end));
        }
        // 整段都在取消范围内的待办不用再排队心跳了；引擎取到时也会直接跳过。
        if let Ok(mut pending) = self.pending.lock() {
            pending.retain(|(key, start, pending_end), _| {
                !(*key == transfer_key && offset <= *start && *pending_end <= end)
            });
        }
    }

    /// 这条请求是否整段都被取消了？
    ///
    /// 只有取消区间覆盖整个（4 KiB 对齐后的）请求区间才算。取消只覆盖一部分时，其余数据
    /// 可能仍有未完成的 IO，继续取完整块最多多传一点，不会出错。
    #[must_use]
    pub fn is_cancelled(&self, job: &FetchJob) -> bool {
        if job.transfer_key == 0 {
            return true;
        }
        let Some((start, end)) = aligned_fetch_range(job.offset, job.length, job.file_size) else {
            return false;
        };
        self.cancelled
            .lock()
            .map(|map| {
                map.get(&job.transfer_key).is_some_and(|ranges| {
                    ranges.iter().any(|&(s, e)| s <= start && e >= end)
                })
            })
            .unwrap_or(false)
    }
}

/// `FileIdentity` 是我们建占位符时写进去的 UTF-16 相对路径（带结尾 0）。
unsafe fn file_identity_name(info: &CF_CALLBACK_INFO) -> String {
    if info.FileIdentity.is_null() || info.FileIdentityLength == 0 {
        return String::new();
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(info.FileIdentity as *const u8, info.FileIdentityLength as usize)
    };
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

unsafe extern "system" fn fetch_data_callback(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() || params.is_null() {
            return;
        }
        // 指针只在回调期间有效：该拷的都先拷走，处理放到别的线程。
        let info = unsafe { &*info };
        let params = unsafe { &*params };
        let context = info.CallbackContext;
        if context.is_null() {
            return;
        }
        let state = unsafe { &*(context as *const CallbackState) };

        let fetch = unsafe { params.Anonymous.FetchData };
        let job = FetchJob {
            name: unsafe { callback_relative_name(state, info) },
            offset: fetch.RequiredFileOffset,
            length: fetch.RequiredLength,
            file_size: info.FileSize,
            transfer_key: info.TransferKey,
            connection_key: info.ConnectionKey.0,
            optional_offset: fetch.OptionalFileOffset,
            optional_length: fetch.OptionalLength,
        };

        let aligned = aligned_fetch_range(job.offset, job.length, job.file_size);
        if let Some((start, end)) = aligned {
            // transfer_key 会被复用：新请求先清掉与它重叠的旧取消记录。
            state.clear_cancelled_overlapping(job.transfer_key, start, end);
            state.register_pending(job.connection_key, job.transfer_key, start, end);
        }
        let transfer_key = job.transfer_key;
        let sent = state
            .sender
            .lock()
            .map(|sender| sender.send(CallbackEvent::Fetch(job)).is_ok())
            .unwrap_or(false);
        if !sent {
            if let Some((start, end)) = aligned {
                state.clear_pending(transfer_key, start, end);
            }
        }
    }));
}

/// 把 PCWSTR 拷成 String（指针只在回调期间有效）。
unsafe fn wide_ptr_to_string(pointer: PCWSTR) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    loop {
        let unit = unsafe { *pointer.0.add(len) };
        if unit == 0 {
            break;
        }
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(pointer.0, len) };
    String::from_utf16_lossy(slice)
}

/// NormalizedPath（卷相对，比如 `\\Users\\...\\root\\a.txt`）→ 文件夹相对名（`a.txt`）。
fn relative_from_normalized(state: &CallbackState, normalized: PCWSTR) -> String {
    let text = unsafe { wide_ptr_to_string(normalized) };
    let text = text.replace('/', "\\");
    // 去掉盘符（`D:\...` → `\...`）；NormalizedPath 一般本来就是卷相对的。
    let text = if text.len() >= 2 && text.as_bytes()[1] == b':' {
        text[2..].to_owned()
    } else {
        text
    };
    let lower = text.to_lowercase();
    if !lower.starts_with(&state.root_relative) {
        return String::new();
    }
    let rest = &text[state.root_relative.len()..];
    rest.trim_start_matches('\\').replace('\\', "/")
}

/// 回调里取当前相对路径：优先用平台给的 `NormalizedPath`（占位符改名/移动后也是当前路径），
/// 取不到时再退回我们自己写进 FileIdentity 的相对路径。
unsafe fn callback_relative_name(state: &CallbackState, info: &CF_CALLBACK_INFO) -> String {
    let from_path = relative_from_normalized(state, info.NormalizedPath);
    if !from_path.is_empty() {
        return from_path;
    }
    unsafe { file_identity_name(info) }
}

/// 用户（资源管理器「释放空间」）要求脱水：**必须马上确认**，否则 60 秒后失败。
unsafe extern "system" fn dehydrate_callback(
    info: *const CF_CALLBACK_INFO,
    _params: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        let info = unsafe { &*info };
        println!("[winfs] NOTIFY_DEHYDRATE 收到（transfer_key={}）", info.TransferKey);
        match unsafe { ack_dehydrate(info) } {
            Ok(()) => println!("[winfs] ACK_DEHYDRATE 已发"),
            Err(e) => println!("[winfs] ACK_DEHYDRATE 失败：{e}"),
        }

        let context = info.CallbackContext;
        if context.is_null() {
            return;
        }
        let state = unsafe { &*(context as *const CallbackState) };
        let name = unsafe { callback_relative_name(state, info) };
        if let Ok(sender) = state.sender.lock() {
            let _ = sender.send(CallbackEvent::DehydrateRequested { name });
        }
    }));
}

unsafe extern "system" fn dehydrate_completion_callback(
    info: *const CF_CALLBACK_INFO,
    _params: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        let info = unsafe { &*info };
        let context = info.CallbackContext;
        if context.is_null() {
            return;
        }
        let state = unsafe { &*(context as *const CallbackState) };
        let name = unsafe { callback_relative_name(state, info) };
        if let Ok(sender) = state.sender.lock() {
            let _ = sender.send(CallbackEvent::Dehydrated { name });
        }
    }));
}

unsafe extern "system" fn cancel_fetch_data_callback(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() || params.is_null() {
            return;
        }
        let info = unsafe { &*info };
        let params = unsafe { &*params };
        let context = info.CallbackContext;
        if context.is_null() {
            return;
        }
        let state = unsafe { &*(context as *const CallbackState) };
        // Windows 可能只取消原 Required 区间的一部分；FileOffset/Length 给出不再需要的范围。
        let cancel = unsafe { params.Anonymous.Cancel };
        let range = unsafe { cancel.Anonymous.FetchData };
        state.record_cancel(info.TransferKey, range.FileOffset, range.Length);
    }));
}

/// 回调表：要活到连接断开为止，所以放静态。里面是函数指针，不是 Send/Sync 的
/// 类型，只能手工断言（表本身是不可变的）。
struct CallbackTable([CF_CALLBACK_REGISTRATION; 5]);
unsafe impl Sync for CallbackTable {}

static CALLBACKS: CallbackTable = CallbackTable([
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_FETCH_DATA,
        Callback: Some(fetch_data_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
        Callback: Some(cancel_fetch_data_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
        Callback: Some(dehydrate_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE_COMPLETION,
        Callback: Some(dehydrate_completion_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NONE,
        Callback: None,
    },
]);

/// 注册一个同步根（没有就建；已经注册过就先撤掉再建）。
pub fn register_sync_root(root: &Path, version: &str, identity: &[u8]) -> Result<(), String> {
    let root_text = root.to_string_lossy().into_owned();
    let root_w = wide(&root_text);
    let name_w = wide("SyncTClient Next");
    let version_w = wide(version);

    let registration = CF_SYNC_REGISTRATION {
        StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(name_w.as_ptr()),
        ProviderVersion: PCWSTR(version_w.as_ptr()),
        SyncRootIdentity: identity.as_ptr() as *const c_void,
        SyncRootIdentityLength: identity.len() as u32,
        FileIdentity: std::ptr::null(),
        FileIdentityLength: 0,
        ProviderId: PROVIDER_ID,
    };
    let policies = CF_SYNC_POLICIES {
        StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            // 按需水合：读多少先水合多少；Progressive 会在用户句柄仍打开时继续在后台补齐。
            // 旧的 Full 注册（读 1 字节也要求整文件）由 WinRT 路径负责升级。
            Primary: CF_HYDRATION_POLICY_PROGRESSIVE,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
        HardLink: CF_HARDLINK_POLICY_NONE,
        PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
    };

    // 已经注册过（上一次运行留下的，或者上一回崩了）：直接沿用。
    // 千万别先 CfUnregisterSyncRoot —— 它会把根里的占位符文件删掉（实测），
    // 然后我们的扫描会把它们当成本地删除通告给对端。
    // 注意：CFAPI 这条回退路径无法就地升级旧策略；已有 Full 注册要等 WinRT 路径
    // （Register 同 ID 会刷新注册信息）或手动重建同步根后才会变成 Progressive。
    if is_registered(root) {
        return Ok(());
    }

    unsafe {
        CfRegisterSyncRoot(
            PCWSTR(root_w.as_ptr()),
            &registration,
            &policies,
            CF_REGISTER_FLAG_NONE,
        )
        .map_err(|e| format!("CfRegisterSyncRoot: {e}"))
    }
}

/// 这个文件夹已经是一个注册过的同步根了吗？
fn is_registered(root: &Path) -> bool {
    let root_w = wide(&root.to_string_lossy());
    let mut info = CF_SYNC_ROOT_BASIC_INFO { SyncRootFileId: 0 };
    let mut returned = 0u32;
    let result = unsafe {
        CfGetSyncRootInfoByPath(
            PCWSTR(root_w.as_ptr()),
            CF_SYNC_ROOT_INFO_BASIC,
            (&raw mut info).cast::<c_void>(),
            size_of::<CF_SYNC_ROOT_BASIC_INFO>() as u32,
            Some(&mut returned),
        )
    };
    result.is_ok()
}

/// 撤掉同步根的注册。
///
/// 注意：CfUnregisterSyncRoot 会把根里的占位符文件一起删掉。正常运行退出
/// 不要调它 —— 同步根要像 OneDrive 那样活过进程重启。
pub fn unregister_sync_root(root: &Path) {
    let root_w = wide(&root.to_string_lossy());
    unsafe {
        let _ = CfUnregisterSyncRoot(PCWSTR(root_w.as_ptr()));
    }
}

/// 连上同步根后拿到的东西。
pub struct MountConnection {
    pub key: i64,
    pub state: Arc<CallbackState>,
    pub events: Receiver<CallbackEvent>,
}

/// 排队中的 `FETCH_DATA` 也要定期报进度：Windows 的 60 秒超时从回调进来时就开始算，
/// 不是等引擎轮到它才开始算。活跃请求由 `serve_fetch` 的心跳负责；这里只覆盖引擎还没
/// 取走（`next_fetch` 会清掉 pending）的请求，每 10 秒报一次 `done=0`。
fn start_queued_heartbeat(state: &Arc<CallbackState>) {
    const INTERVAL: Duration = Duration::from_secs(10);
    let weak = Arc::downgrade(state);
    let spawned = std::thread::Builder::new()
        .name("stc-fetch-queued-heartbeat".to_owned())
        .spawn(move || loop {
            std::thread::sleep(INTERVAL);
            let Some(state) = weak.upgrade() else {
                return;
            };
            let pending: Vec<PendingFetch> = {
                let guard = state
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.values().copied().collect()
            };
            for item in pending {
                report_progress(item.connection_key, item.transfer_key, item.total, 0);
                println!(
                    "[winfs] 排队水合心跳：transfer_key={}（0/{} B）",
                    item.transfer_key, item.total
                );
            }
        });
    if let Err(e) = spawned {
        println!("[winfs] 排队水合心跳线程启动失败：{e}");
    }
}

/// 注册回调并连上同步根。
pub fn connect_sync_root(root: &Path) -> Result<MountConnection, String> {
    let root_w = wide(&root.to_string_lossy());
    let (sender, events) = channel();

    // 卷相对路径（小写，没有盘符）——回调里的 NormalizedPath 就是这个形状。
    let root_text = root.to_string_lossy().replace('/', "\\");
    let root_text = if root_text.len() >= 2 && root_text.as_bytes()[1] == b':' {
        root_text[2..].to_owned()
    } else {
        root_text
    };
    let root_relative = root_text.trim_end_matches('\\').to_lowercase();

    let state = Arc::new(CallbackState {
        sender: Mutex::new(sender),
        cancelled: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        root_relative,
    });

    let context = Arc::as_ptr(&state) as *const c_void;
    let flags = CF_CONNECT_FLAGS(
        CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH.0 | CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO.0,
    );

    let key = unsafe {
        CfConnectSyncRoot(
            PCWSTR(root_w.as_ptr()),
            CALLBACKS.0.as_ptr(),
            Some(context),
            flags,
        )
    }
    .map_err(|e| format!("CfConnectSyncRoot: {e}"))?;

    start_queued_heartbeat(&state);
    Ok(MountConnection {
        key: key.0,
        state,
        events,
    })
}

/// 断开同步根（回调表不用释放——它是静态的）。
pub fn disconnect_sync_root(key: i64) {
    unsafe {
        let _ = CfDisconnectSyncRoot(CF_CONNECTION_KEY(key));
    }
}

/// 把 Unix 秒 + 纳秒换成 FILETIME（100 纳秒一格，从 1601 年起）。
fn filetime_from(modified_s: i64, modified_ns: i32) -> i64 {
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    (modified_s + EPOCH_DIFF_SECS) * 10_000_000 + (i64::from(modified_ns) / 100)
}

/// 建一个占位符。目录就建成普通目录；已经存在的文件不动。
pub fn create_placeholder(root: &Path, file: &FileInfo) -> Result<(), String> {
    let relative = file.name.replace('/', "\\");
    let target = root.join(&relative);

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败 {parent:?}: {e}"))?;
    }

    if file.r#type == FileInfoType::Directory as i32 {
        std::fs::create_dir_all(&target).map_err(|e| format!("建目录失败 {target:?}: {e}"))?;
        return Ok(());
    }

    if target.exists() {
        return Ok(());
    }

    let parent = target
        .parent()
        .ok_or_else(|| "没有父目录".to_owned())?;
    let leaf = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let leaf_w = wide(&leaf);
    let identity_w = wide(&file.name);

    let time = filetime_from(file.modified_s, file.modified_ns);
    let mut info = CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: PCWSTR(leaf_w.as_ptr()),
        FsMetadata: CF_FS_METADATA {
            BasicInfo: FILE_BASIC_INFO {
                CreationTime: time,
                LastAccessTime: time,
                LastWriteTime: time,
                ChangeTime: time,
                FileAttributes: FILE_ATTRIBUTE_NORMAL.0,
            },
            FileSize: file.size.max(0),
        },
        FileIdentity: identity_w.as_ptr() as *const c_void,
        FileIdentityLength: (identity_w.len() * 2) as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
        Result: HRESULT(0),
        CreateUsn: 0,
    };

    let parent_w = wide(&parent.to_string_lossy());
    let mut processed = 0u32;

    let call = unsafe {
        CfCreatePlaceholders(
            PCWSTR(parent_w.as_ptr()),
            std::slice::from_mut(&mut info),
            CF_CREATE_FLAG_NONE,
            Some(&mut processed),
        )
    };

    if call.is_err() {
        return Err(format!("CfCreatePlaceholders: {call:?}"));
    }
    if processed < 1 {
        return Err(format!("一个都没建（processed={processed}）"));
    }
    if info.Result.is_err() {
        return Err(format!("占位符结果：{:?}", info.Result));
    }

    Ok(())
}

/// CfExecute 的 ParamSize：ParamSize 字段（对齐到 8 字节）+ union 的 TransferData 成员。
fn transfer_data_param_size() -> u32 {
    (size_of::<usize>() + size_of::<CF_OPERATION_PARAMETERS_0_0>()) as u32
}

fn execute_transfer(
    connection_key: i64,
    transfer_key: i64,
    offset: i64,
    length: i64,
    buffer: *const c_void,
    status: i32,
) -> Result<(), String> {
    let operation = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
        ConnectionKey: CF_CONNECTION_KEY(connection_key),
        TransferKey: transfer_key,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: 0,
    };
    let mut parameters = CF_OPERATION_PARAMETERS {
        ParamSize: transfer_data_param_size(),
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_0 {
                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: NTSTATUS(status),
                Buffer: buffer,
                Offset: offset,
                Length: length,
            },
        },
    };

    let result = unsafe { CfExecute(&operation, &mut parameters) };
    match result {
        Ok(()) => Ok(()),
        // 0x8007018E: 这个范围已经被填好了（别的传输交过了）——不是错。
        Err(e) if (e.code().0 as u32) == 0x8007_018E => Ok(()),
        Err(e) => Err(format!("CfExecute: {e}")),
    }
}

/// 把一块数据交给 Windows。缓冲区要 4 KiB 对齐，所以单独分配。
pub fn transfer_data(
    connection_key: i64,
    transfer_key: i64,
    offset: i64,
    data: &[u8],
) -> Result<(), String> {
    let layout = std::alloc::Layout::from_size_align(data.len().max(1), SECTOR)
        .map_err(|e| format!("布局：{e}"))?;
    let buffer = unsafe { std::alloc::alloc(layout) };
    if buffer.is_null() {
        return Err("分配对齐缓冲区失败".to_owned());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len());
    }

    let result = execute_transfer(
        connection_key,
        transfer_key,
        offset,
        data.len() as i64,
        buffer as *const c_void,
        0,
    );

    unsafe { std::alloc::dealloc(buffer, layout) };
    result
}

/// 告诉 Windows 这次水合失败了（STATUS_UNSUCCESSFUL）。
pub fn fail_transfer(connection_key: i64, transfer_key: i64, offset: i64, length: i64) {
    let status = 0xC000_0001u32 as i32;
    let _ = execute_transfer(
        connection_key,
        transfer_key,
        offset,
        length.max(1),
        std::ptr::null(),
        status,
    );
}

/// 报一声进度 —— 长时间传输时 Windows 要知道我们还在干活。
pub fn report_progress(connection_key: i64, transfer_key: i64, total: i64, done: i64) {
    unsafe {
        let _ = CfReportProviderProgress(
            CF_CONNECTION_KEY(connection_key),
            transfer_key,
            total,
            done,
        );
    }
}

// ------------------------------------------------------------ 脱水 / 固定

/// 回 `ACK_DEHYDRATE`。用户一按「释放空间」，Windows 就等这个确认。
unsafe fn ack_dehydrate(info: &CF_CALLBACK_INFO) -> Result<(), String> {
    let operation = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_ACK_DEHYDRATE,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: 0,
    };
    let mut parameters = CF_OPERATION_PARAMETERS {
        ParamSize: (size_of::<usize>() + size_of::<CF_OPERATION_PARAMETERS_0_5>()) as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            AckDehydrate: CF_OPERATION_PARAMETERS_0_5 {
                Flags: CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
                CompletionStatus: NTSTATUS(0),
                FileIdentity: std::ptr::null(),
                FileIdentityLength: 0,
            },
        },
    };
    let result = unsafe { CfExecute(&operation, &mut parameters) };
    result.map_err(|e| format!("{e}"))
}

/// 自己把一个已水合的文件脱水（缓存上限驱逐）。
///
/// 句柄要写权限；共享读写给别的读者留门（老代码踩过的坑）。
pub fn dehydrate_placeholder(path: &Path) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());

    match unsafe { CfDehydratePlaceholder(handle, 0, -1, CF_DEHYDRATE_FLAG_NONE, None) } {
        Ok(()) => {
            // 「已释放」记上未固定 —— Explorer 才会把它显示成云朵。
            let _ = unsafe {
                CfSetPinState(handle, CF_PIN_STATE_UNPINNED, CF_SET_PIN_FLAG_NONE, None)
            };
            Ok(())
        }
        Err(e) => Err(format!("CfDehydratePlaceholder: {e}")),
    }
}

const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const ATTR_PINNED: u32 = 0x0008_0000;
const ATTR_UNPINNED: u32 = 0x0010_0000;

/// 这个文件现在有完整内容吗？（占位符有 RecallOnDataAccess / Offline 属性）
pub fn is_hydrated(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let attrs = meta.file_attributes();
            attrs & ATTR_RECALL_ON_DATA_ACCESS == 0 && attrs & ATTR_OFFLINE == 0
        }
        Err(_) => false,
    }
}

/// 查询占位符当前实际在磁盘上的水合区间 `[start, end)`（启动对账用）。
///
/// 只读属性，不会触发水合；`CF_PLACEHOLDER_RANGE_INFO_ONDISK` 是盘上实际存在的字节。
/// 非占位符会返回错误，空占位符可能返回空区间；调用方都按「没有可恢复区间」处理。
pub fn placeholder_on_disk_ranges(path: &Path) -> Result<Vec<(i64, i64)>, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    // 文档说只要求 READ_ATTRIBUTES；不要用普通 File::open（GENERIC_READ），
    // 以免在按需水合策略下意外触发读写路径。
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());

    const CHUNK: usize = 64;
    let mut ranges = Vec::new();
    let mut next_offset: i64 = 0;
    loop {
        let mut buffer = [CF_FILE_RANGE::default(); CHUNK];
        let mut returned: u32 = 0;
        let result = unsafe {
            CfGetPlaceholderRangeInfo(
                handle,
                CF_PLACEHOLDER_RANGE_INFO_ONDISK,
                next_offset,
                -1, // CF_EOF：从 next_offset 到文件末尾
                buffer.as_mut_ptr().cast::<c_void>(),
                (buffer.len() * size_of::<CF_FILE_RANGE>()) as u32,
                Some(&mut returned),
            )
        };

        let entries = (returned as usize) / size_of::<CF_FILE_RANGE>();
        if entries > buffer.len() {
            return Err(format!("CfGetPlaceholderRangeInfo 返回的区间数不对：{entries}"));
        }
        for range in &buffer[..entries] {
            if range.Length > 0 {
                ranges.push((range.StartingOffset, range.StartingOffset + range.Length));
            }
        }

        match result {
            Ok(()) => {
                let Some(last) = buffer[..entries].last() else {
                    break;
                };
                let end = last.StartingOffset + last.Length;
                if end <= next_offset {
                    break;
                }
                // 成功不代表已经到文件末尾：继续从上一段结束处往后查，直到
                // 没有更多区间（下一次会返回空或 ERROR_HANDLE_EOF）。
                next_offset = end;
            }
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                let Some(last) = buffer[..entries].last() else {
                    return Err("CfGetPlaceholderRangeInfo: ERROR_MORE_DATA 但没有区间".to_owned());
                };
                let end = last.StartingOffset + last.Length;
                if end <= next_offset {
                    return Err("CfGetPlaceholderRangeInfo: 区间没有向前推进".to_owned());
                }
                next_offset = end;
            }
            Err(e) if e.code() == ERROR_HANDLE_EOF.to_hresult() => break,
            Err(e) if e.code() == ERROR_NOT_A_CLOUD_FILE.to_hresult() => {
                return Err("不是云文件占位符".to_owned());
            }
            Err(e) => return Err(format!("CfGetPlaceholderRangeInfo：{e}")),
        }
    }
    Ok(ranges)
}

/// 读取占位符 `FileIdentity` 里存的相对路径（创建时写进去的 UTF-16）。
///
/// 不是占位符或读不到返回 `None`。用于扫描前的本地改名对账：Windows 在占位符改名后
/// 不会自动改这个 blob，我们据此判断“新名字其实来自旧名字”。
pub fn placeholder_file_identity(path: &Path) -> Option<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .open(path)
        .ok()?;
    let handle = HANDLE(file.as_raw_handle());
    let header = size_of::<CF_PLACEHOLDER_STANDARD_INFO>();
    let mut data = vec![0u8; header + 4096];
    let mut returned = 0u32;
    let result = unsafe {
        CfGetPlaceholderInfo(
            handle,
            CF_PLACEHOLDER_INFO_STANDARD,
            data.as_mut_ptr().cast::<c_void>(),
            data.len() as u32,
            Some(&mut returned),
        )
    };
    if result.is_err() {
        return None;
    }
    let returned = returned as usize;
    if returned < header || returned > data.len() {
        return None;
    }
    let info = unsafe { &*(data.as_ptr() as *const CF_PLACEHOLDER_STANDARD_INFO) };
    let length = info.FileIdentityLength as usize;
    if length == 0 {
        return Some(String::new());
    }
    let base = std::ptr::addr_of!(info.FileIdentity) as *const u8;
    let offset = unsafe { base.offset_from(data.as_ptr()) };
    if offset < 0 || offset as usize + length > returned {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(base, length) };
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Some(String::from_utf16_lossy(&units))
}

/// 占位符改名/移动后，把它的 `FileIdentity` 更新为当前相对路径。
///
/// 不改内容、不脱水；只更新身份 blob。需要句柄有写数据权限。
pub fn update_placeholder_identity(path: &Path, identity: &str) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    let identity_w = wide(identity);
    unsafe {
        CfUpdatePlaceholder(
            handle,
            None,
            Some(identity_w.as_ptr().cast::<c_void>()),
            (identity_w.len() * 2) as u32,
            None,
            CF_UPDATE_FLAG_NONE,
            None,
            None,
        )
    }
    .map_err(|e| format!("CfUpdatePlaceholder：{e}"))
}

/// 本地新文件上传完成、对端已经确认后：转成**已水合占位符**。
///
/// 只转换、不脱水（不带 `CF_CONVERT_FLAG_DEHYDRATE`），本地内容原样保留；
/// 标成 in-sync，FileIdentity 写入相对路径。之后用户可以「释放空间」或由缓存策略
/// 选择性释放，默认不会自动清掉。
pub fn convert_to_placeholder(path: &Path, identity: &str) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    let identity_w = wide(identity);
    unsafe {
        CfConvertToPlaceholder(
            handle,
            Some(identity_w.as_ptr().cast::<c_void>()),
            (identity_w.len() * 2) as u32,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            None,
            None,
        )
    }
    .map_err(|e| format!("CfConvertToPlaceholder：{e}"))
}

/// 占位符在本地修改、上传完成且对端确认后：把 in-sync 标回来（不脱水、不改 pin）。
pub fn set_in_sync(path: &Path) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    unsafe {
        CfSetInSyncState(
            handle,
            CF_IN_SYNC_STATE_IN_SYNC,
            CF_SET_IN_SYNC_FLAG_NONE,
            None,
        )
    }
    .map_err(|e| format!("CfSetInSyncState：{e}"))
}

/// 用户把它设成「始终保留」了吗？（FILE_ATTRIBUTE_PINNED）
pub fn is_pinned(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.file_attributes() & ATTR_PINNED != 0,
        Err(_) => false,
    }
}

/// 设置一个占位符的「固定」状态（资源管理器「始终保留在此设备上」等价）。
pub fn set_pin_state(path: &Path, state: CF_PIN_STATE) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    unsafe { CfSetPinState(handle, state, CF_SET_PIN_FLAG_NONE, None) }
        .map_err(|e| format!("CfSetPinState: {e}"))
}

/// 用户显式点了「释放空间」吗？（FILE_ATTRIBUTE_UNPINNED 被设上了）
///
/// 「释放空间」动词本身只设这个属性，不会自动脱水 —— provider 看到它之后
/// 自己调 `CfDehydratePlaceholder`（平台这时才发 NOTIFY_DEHYDRATE）。
pub fn is_unpinned(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.file_attributes() & ATTR_UNPINNED != 0,
        Err(_) => false,
    }
}

/// 把「未固定」清回 unspecified（水合完成后调：读到的东西不该被当成要释放）。
pub fn clear_unpinned(path: &Path) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    // 用户刚点了「始终保留」：PINNED 不能清（CfSetPinState(Unspecified) 会连它一起清）。
    if is_pinned(path) {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    unsafe { CfSetPinState(handle, CF_PIN_STATE_UNSPECIFIED, CF_SET_PIN_FLAG_NONE, None) }
        .map_err(|e| format!("CfSetPinState(Unspecified)：{e}"))
}

/// 主动水合一个占位符（PINNED 之后要做的：把内容拉下来）。
///
/// 注意旧 C# 实测过：provider 自己调它，FETCH_DATA 可能不被正常服务。
/// 待实测确认。
pub fn hydrate_placeholder(path: &Path) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("打开文件失败：{e}"))?;
    let handle = HANDLE(file.as_raw_handle());
    unsafe { CfHydratePlaceholder(handle, 0, -1, CF_HYDRATE_FLAG_NONE, None) }
        .map_err(|e| format!("CfHydratePlaceholder：{e}"))
}

/// 设成「始终保留」（PINNED）。
pub fn pin(path: &Path) -> Result<(), String> {
    set_pin_state(path, CF_PIN_STATE_PINNED)
}

#[cfg(test)]
mod tests {
    use super::{CallbackEvent, CallbackState};
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::Mutex;
    use stc_folder::engine::FetchJob;

    fn job(transfer_key: i64, offset: i64, length: i64, file_size: i64) -> FetchJob {
        FetchJob {
            name: "x".to_owned(),
            offset,
            length,
            file_size,
            transfer_key,
            connection_key: 7,
            optional_offset: 0,
            optional_length: 0,
        }
    }

    fn state() -> (CallbackState, Receiver<CallbackEvent>) {
        let (sender, events) = channel();
        (
            CallbackState {
                sender: Mutex::new(sender),
                cancelled: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                root_relative: String::new(),
            },
            events,
        )
    }

    #[test]
    fn queued_fetch_pending_is_cleared_when_started_or_cancelled() {
        let (state, _events) = state();
        state.register_pending(7, 11, 0, 4096);
        state.register_pending(7, 12, 0, 8192);
        assert_eq!(state.pending.lock().unwrap().len(), 2);

        // 引擎取走 → 排队心跳停，由引擎心跳接管。
        state.clear_pending(11, 0, 4096);
        assert!(!state.pending.lock().unwrap().contains_key(&(11, 0, 4096)));
        assert!(state.pending.lock().unwrap().contains_key(&(12, 0, 8192)));

        // Windows 取消 → 也停。
        state.record_cancel(12, 0, 8192);
        assert!(state.pending.lock().unwrap().is_empty());
        assert!(state.is_cancelled(&job(12, 0, 8192, 8192)));
    }

    #[test]
    fn zero_or_negative_total_is_not_queued() {
        let (state, _events) = state();
        state.register_pending(7, 13, 0, 0);
        state.register_pending(7, 14, 0, -1);
        assert!(state.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn reused_transfer_key_with_a_new_range_is_not_cancelled() {
        let (state, _events) = state();
        const FILE: i64 = 33_554_432;

        // 上一轮后台预取在这个 key 上取消了 [16777216+131072, +4096)。
        state.record_cancel(42, 16_908_288, 4096);

        // 新请求（同一 key、不同区间）不能被旧取消误伤。
        let new_job = job(42, 131_072, 1_048_576, FILE);
        assert!(!state.is_cancelled(&new_job));

        // 新 FETCH_DATA 到达时清掉重叠旧取消；这次请求自己的整段取消才生效。
        state.clear_cancelled_overlapping(42, 131_072, 1_179_648);
        state.record_cancel(42, 131_072, 1_048_576);
        assert!(state.is_cancelled(&new_job));

        // 只取消其中一部分：其余数据可能还被别的 I/O 需要，不中止整个请求。
        state.cancelled.lock().unwrap().clear();
        state.record_cancel(42, 131_072, 4096);
        assert!(!state.is_cancelled(&new_job));

        // 旧取消即使还在，同区间的新请求到达时也会清掉它，不会永久毒化 key。
        state.cancelled.lock().unwrap().clear();
        state.record_cancel(42, 0, 8192);
        let same_range = job(42, 0, 8192, FILE);
        assert!(state.is_cancelled(&same_range));
        state.clear_cancelled_overlapping(42, 0, 8192);
        assert!(!state.is_cancelled(&same_range));
    }

    #[test]
    fn pending_is_tracked_per_range_for_reused_transfer_keys() {
        let (state, _events) = state();
        state.register_pending(7, 42, 0, 4096);
        state.register_pending(7, 42, 8192, 12288);
        assert_eq!(state.pending.lock().unwrap().len(), 2);

        state.record_cancel(42, 0, 4096);
        let pending = state.pending.lock().unwrap();
        assert!(!pending.contains_key(&(42, 0, 4096)));
        assert!(pending.contains_key(&(42, 8192, 12288)));
    }
}
