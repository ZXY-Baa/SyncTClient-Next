//! 把 CFAPI 的回调事件接到引擎的 `PlaceholderHost` 接口上。

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;

use stc_folder::engine::{FetchJob, PlaceholderHost};
use stc_protocol::messages::FileInfo;

use crate::cfapi::{self, CallbackEvent, CallbackState};

/// CFAPI 宿主：引擎通过它建占位符、取水合请求、把数据交回 Windows。
pub struct CfHost {
    pub root: PathBuf,
    pub connection_key: i64,
    pub state: Arc<CallbackState>,
    pub events: Receiver<CallbackEvent>,
}

impl CfHost {
    #[must_use]
    pub fn new(
        root: PathBuf,
        connection_key: i64,
        state: Arc<CallbackState>,
        events: Receiver<CallbackEvent>,
    ) -> Self {
        Self {
            root,
            connection_key,
            state,
            events,
        }
    }
}

impl PlaceholderHost for CfHost {
    fn create_placeholder(&mut self, file: &FileInfo) -> Result<(), String> {
        cfapi::create_placeholder(&self.root, file)
    }

    fn next_fetch(&mut self) -> Option<FetchJob> {
        loop {
            match self.events.try_recv() {
                Ok(CallbackEvent::Fetch(job)) => return Some(job),
                Ok(CallbackEvent::Cancel { transfer_key }) => {
                    let _ = transfer_key;
                    // CallbackState 里已经记下了（callback 直接写的），这里不用再做。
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
        self.state.is_cancelled(job.transfer_key) || job.transfer_key == 0
    }
}