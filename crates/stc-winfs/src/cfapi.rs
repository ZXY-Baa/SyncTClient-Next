//! CFAPI（Windows Cloud Files）薄封装。
//!
//! 只做三件事：注册/连接同步根、建占位符、把水合数据交回 Windows。
//! 策略和时序照着微软文档，以及在旧客户端里踩过的坑：
//! - 占位符带 MARK_IN_SYNC 建，否则 Explorer 一直转圈；
//! - FETCH_DATA 回调里只把参数拷出来就返回，真正的取数在别的线程；
//! - CfExecute 的 ParamSize 是「ParamSize 字段 + 8 字节对齐的 union 成员」，
//!   不是 sizeof(CF_OPERATION_PARAMETERS)；
//! - 传数据前缓冲区要 4 KiB 对齐；0x8007018E 表示「这个范围已经填好了」，不算错。

use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use windows::core::{GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Storage::CloudFilters::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO};

use stc_folder::engine::FetchJob;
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
}

/// 回调里能拿到的共享状态（注册时当 CallbackContext 传进去）。
pub struct CallbackState {
    sender: Mutex<Sender<CallbackEvent>>,
    cancelled: Mutex<HashSet<i64>>,
}

impl CallbackState {
    fn cancel(&self, transfer_key: i64) {
        if let Ok(mut set) = self.cancelled.lock() {
            set.insert(transfer_key);
        }
    }

    #[must_use]
    pub fn is_cancelled(&self, transfer_key: i64) -> bool {
        self.cancelled
            .lock()
            .map(|set| set.contains(&transfer_key))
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
            name: unsafe { file_identity_name(info) },
            offset: fetch.RequiredFileOffset,
            length: fetch.RequiredLength,
            file_size: info.FileSize,
            transfer_key: info.TransferKey,
            connection_key: info.ConnectionKey.0,
        };

        if let Ok(sender) = state.sender.lock() {
            let _ = sender.send(CallbackEvent::Fetch(job));
        }
    }));
}

unsafe extern "system" fn cancel_fetch_data_callback(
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
        state.cancel(info.TransferKey);
    }));
}

/// 回调表：要活到连接断开为止，所以放静态。里面是函数指针，不是 Send/Sync 的
/// 类型，只能手工断言（表本身是不可变的）。
struct CallbackTable([CF_CALLBACK_REGISTRATION; 3]);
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
            Primary: CF_HYDRATION_POLICY_FULL,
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

    // 上一回没收拾干净（崩溃、强杀）：先撤掉再注册。
    unsafe {
        let _ = CfUnregisterSyncRoot(PCWSTR(root_w.as_ptr()));
        CfRegisterSyncRoot(
            PCWSTR(root_w.as_ptr()),
            &registration,
            &policies,
            CF_REGISTER_FLAG_NONE,
        )
        .map_err(|e| format!("CfRegisterSyncRoot: {e}"))
    }
}

/// 撤掉同步根的注册。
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

/// 注册回调并连上同步根。
pub fn connect_sync_root(root: &Path) -> Result<MountConnection, String> {
    let root_w = wide(&root.to_string_lossy());
    let (sender, events) = channel();
    let state = Arc::new(CallbackState {
        sender: Mutex::new(sender),
        cancelled: Mutex::new(HashSet::new()),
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