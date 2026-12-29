//! 把 CFAPI 的回调事件接到引擎的 `PlaceholderHost` 接口上。

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;

use stc_folder::engine::{FetchJob, PlaceholderHost, aligned_fetch_range};
use stc_protocol::messages::FileInfo;

use crate::cfapi::{self, CallbackEvent, CallbackState};
use crate::watcher::FsWatcher;

/// CFAPI 宿主：引擎通过它建占位符、取水合请求、把数据交回 Windows，
/// 以及缓存驱逐时的脱水和固定状态查询。
pub struct CfHost {
    pub root: PathBuf,
    pub connection_key: i64,
    pub state: Arc<CallbackState>,
    pub events: Receiver<CallbackEvent>,
    /// 平台/用户自己脱水完的文件名，等引擎来取。
    dehydrated: Vec<String>,
    /// 文件系统变化通知（属性 / 名字 / 大小 / mtime）。
    watcher: Option<FsWatcher>,
}

impl CfHost {
    #[must_use]
    pub fn new(
        root: PathBuf,
        connection_key: i64,
        state: Arc<CallbackState>,
        events: Receiver<CallbackEvent>,
    ) -> Self {
        let watcher = FsWatcher::start(&root);
        Self {
            root,
            connection_key,
            state,
            events,
            dehydrated: Vec::new(),
            watcher,
        }
    }

    fn path_of(&self, name: &str) -> PathBuf {
        let relative: PathBuf = name.split('/').collect();
        self.root.join(relative)
    }
}

impl PlaceholderHost for CfHost {
    fn create_placeholder(&mut self, file: &FileInfo) -> Result<(), String> {
        cfapi::create_placeholder(&self.root, file)
    }

    fn next_fetch(&mut self) -> Option<FetchJob> {
        loop {
            match self.events.try_recv() {
                Ok(CallbackEvent::Fetch(job)) => {
                    // 轮到它了：排队心跳停止，之后由引擎自己的 serve_fetch 心跳接管。
                    if let Some((start, end)) =
                        aligned_fetch_range(job.offset, job.length, job.file_size)
                    {
                        self.state.clear_pending(job.transfer_key, start, end);
                    }
                    return Some(job);
                }
                Ok(CallbackEvent::Cancel { transfer_key }) => {
                    let _ = transfer_key;
                    // CallbackState 里已经记下了（callback 直接写的），这里不用再做。
                }
                Ok(CallbackEvent::DehydrateRequested { name }) => {
                    if !name.is_empty() {
                        println!("[释放] Windows 要释放 {name}");
                    }
                }
                Ok(CallbackEvent::Dehydrated { name }) => {
                    if !name.is_empty() {
                        self.dehydrated.push(name);
                    }
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return None,
            }
        }
    }

    fn transfer(&mut self, job: &FetchJob, offset: i64, data: &[u8]) {
        if let Err(e) = cfapi::transfer_data(job.connection_key, job.transfer_key, offset, data) {
            println!("[winfs] 传块失败（{} @{offset}）：{e}", job.name);
        }
    }

    fn fail(&mut self, job: &FetchJob, offset: i64, length: i64) {
        cfapi::fail_transfer(job.connection_key, job.transfer_key, offset, length);
    }

    fn progress(&mut self, job: &FetchJob, total: i64, done: i64) {
        cfapi::report_progress(job.connection_key, job.transfer_key, total, done);
    }

    fn is_cancelled(&self, job: &FetchJob) -> bool {
        self.state.is_cancelled(job)
    }

    fn is_hydrated(&self, name: &str) -> bool {
        cfapi::is_hydrated(&self.path_of(name))
    }

    fn on_disk_ranges(&self, name: &str) -> Option<Vec<(i64, i64)>> {
        match cfapi::placeholder_on_disk_ranges(&self.path_of(name)) {
            Ok(ranges) => Some(ranges),
            Err(e) => {
                println!("[winfs] 查询 {name} 的盘上水合区间失败：{e}");
                None
            }
        }
    }

    fn placeholder_info(&self, name: &str) -> Option<(String, bool)> {
        let path = self.path_of(name);
        let identity = cfapi::placeholder_file_identity(&path)?;
        Some((identity, cfapi::is_hydrated(&path)))
    }

    fn update_placeholder_identity(&self, name: &str) -> Result<(), String> {
        cfapi::update_placeholder_identity(&self.path_of(name), name)
    }

    fn adopt_after_upload(&self, name: &str) -> Result<bool, String> {
        let path = self.path_of(name);
        if cfapi::placeholder_file_identity(&path).is_some() {
            cfapi::set_in_sync(&path)?;
        } else {
            cfapi::convert_to_placeholder(&path, name)?;
        }
        Ok(true)
    }

    fn is_pinned(&self, name: &str) -> bool {
        cfapi::is_pinned(&self.path_of(name))
    }

    fn is_unpinned(&self, name: &str) -> bool {
        cfapi::is_unpinned(&self.path_of(name))
    }

    fn clear_unpinned(&mut self, name: &str) {
        if let Err(e) = cfapi::clear_unpinned(&self.path_of(name)) {
            println!("[winfs] 清 UNPINNED 失败（{name}）：{e}");
        }
    }

    fn dehydrate(&mut self, name: &str) -> Result<(), String> {
        cfapi::dehydrate_placeholder(&self.path_of(name))
    }

    fn take_dehydrated(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dehydrated)
    }

    fn take_fs_dirty(&mut self) -> bool {
        self.watcher.as_ref().is_some_and(FsWatcher::take_dirty)
    }

    fn set_pinned(&mut self, name: &str) -> Result<(), String> {
        cfapi::pin(&self.path_of(name))
    }

    fn hydrate(&mut self, name: &str) -> Result<(), String> {
        // 不能在引擎线程里同步调：CfHydratePlaceholder 会等 FETCH_DATA，而那个
        // 回调要由引擎线程处理 —— 自己把自己锁死。丢到单独线程去调。
        let path = self.path_of(name);
        std::thread::spawn(move || match cfapi::hydrate_placeholder(&path) {
            Ok(()) => println!("[winfs] CfHydratePlaceholder 返回 OK：{}", path.display()),
            Err(e) => println!("[winfs] CfHydratePlaceholder 失败（{}）：{e}", path.display()),
        });
        Ok(())
    }
}
