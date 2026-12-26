//! 文件系统变化通知：`FindFirstChangeNotificationW` 在单独线程里等，攒个 dirty 标志。
//!
//! 为什么不用 200ms 全量扫描：属性变化（用户点「释放空间」/「始终保留」只改
//! FILE_ATTRIBUTE_*）、新建、改名、改大小都会让这里醒；醒来才去扫盘 / 看 pin。
//! 这是 CloudMirror 示例（ReadDirectoryChangesW）的廉价版：不需要知道具体是哪个
//! 文件，反正下一步都是整树扫一遍 + 看属性。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::Win32::System::Threading::WaitForSingleObject;

/// 一颗同步根的变更通知。丢掉它 = 线程最多 500ms 后自己退出。
pub struct FsWatcher {
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl FsWatcher {
    /// 起一个后台线程盯着 `root`（含子目录）。拿不到句柄就返回 None（引擎会退回轮询）。
    pub fn start(root: &Path) -> Option<Self> {
        let root_w: Vec<u16> = root
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_CREATION
            | FILE_NOTIFY_CHANGE_LAST_WRITE;

        let handle = unsafe {
            FindFirstChangeNotificationW(PCWSTR(root_w.as_ptr()), true, filter)
        }
        .ok()?;
        let raw = handle.0 as usize;

        let dirty = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_dirty = Arc::clone(&dirty);
        let thread_stop = Arc::clone(&stop);

        std::thread::spawn(move || unsafe {
            let handle = windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void);
            loop {
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                let r = WaitForSingleObject(handle, 500);
                if r == windows::Win32::Foundation::WAIT_OBJECT_0 {
                    thread_dirty.store(true, Ordering::Relaxed);
                    if FindNextChangeNotification(handle).is_err() {
                        break;
                    }
                }
            }
            let _ = FindCloseChangeNotification(handle);
        });

        Some(Self { dirty, stop })
    }

    /// 有没有攒到变化？有就清零并返回 true。
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }
}

impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}