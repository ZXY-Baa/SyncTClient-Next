//! 一个文件夹、一条连接上的同步：读头、发索引、拉缺的、应答要块。
//!
//! 第一版很直白：单线程，一块一块地要；收到对端的索引就记下来，
//! 缺的文件排进队列，处理完当前帧后依次拉。

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use prost::Message;
use sha2::{Digest, Sha256};

use stc_protocol::DeviceId;
use stc_protocol::messages::{
    ClusterConfig, Device, ErrorCode, FileInfo, Folder, FolderType, Index, IndexUpdate, MessageType,
    Ping, Request, Response,
};
use stc_protocol::version_vector::{VersionOrder, VersionVector};
use stc_protocol::wire::Frame;
use stc_transport::{Connection, TransportError};

use crate::FolderError;
use crate::scan;
use crate::store::IndexStore;

/// 一次运行的结果，给人看的。
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub downloaded: usize,
    pub served: usize,
    pub updates_sent: usize,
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
        }
    }

    /// 握手之后的整段流程。
    pub fn run(&mut self, duration: Duration) -> Result<SyncReport, FolderError> {
        // 1. 对端的 ClusterConfig（里面有它的索引 ID）
        let peer_cc = self.conn.read_cluster_config()?;
        let peer_index_id = peer_cc
            .folders
            .iter()
            .find(|f| f.id == self.folder_id)
            .and_then(|f| {
                f.devices
                    .iter()
                    .find(|d| d.id.as_slice() == self.peer.as_bytes().as_slice())
            })
            .map_or(0, |d| d.index_id);

        // 2. 扫一遍本地（新建的条目拿序号）
        let initial = scan::scan(&self.root, &self.store, self.own)?;
        let our_index_id = self.store.index_id()?;
        let our_max = self.store.max_sequence()?;
        println!(
            "[扫描] {} 个本地变化，索引 ID {our_index_id}，最大序号 {our_max}",
            initial.len()
        );

        // 3. 回我们的 ClusterConfig
        let own_device = Device {
            id: self.own.as_bytes().to_vec(),
            max_sequence: our_max,
            index_id: our_index_id,
            ..Default::default()
        };
        let peer_device = Device {
            id: self.peer.as_bytes().to_vec(),
            max_sequence: 0,
            index_id: peer_index_id,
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

        // 5. 事件循环
        let started = Instant::now();
        loop {
            match self.conn.read_frame() {
                Ok(frame) => {
                    self.handle(&frame)?;
                    self.drain_queue()?;
                }
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.tick()?;
                    if started.elapsed() >= duration {
                        break;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }

        Ok(self.report.clone())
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
            }
            MessageType::Request => self.serve_request(&frame.payload)?,
            MessageType::Ping => self.conn.write_frame(MessageType::Ping, &Ping {}.encode_to_vec())?,
            MessageType::Close => {
                return Err(FolderError::Other("对端关闭了连接".to_owned()));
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
                self.apply_deletion(file)?;
                continue;
            }
            if self.needs_download(file)? {
                self.queue.push_back(file.clone());
            }
        }
        Ok(())
    }

    fn needs_download(&self, file: &FileInfo) -> Result<bool, FolderError> {
        let local = self.store.local(&file.name)?;
        let Some(local) = local else {
            return Ok(true);
        };
        if local.deleted {
            return Ok(true);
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
        Ok(remote_version.compare(&local_version) == VersionOrder::Newer)
    }

    fn apply_deletion(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let Some(local) = self.store.local(&file.name)? else {
            return Ok(());
        };
        if local.deleted {
            return Ok(());
        }
        let path = self.local_path(&file.name)?;
        let _ = std::fs::remove_file(&path);
        let mut record = file.clone();
        record.sequence = 0;
        self.store.put_local(&record)?;
        Ok(())
    }

    fn drain_queue(&mut self) -> Result<(), FolderError> {
        while let Some(file) = self.queue.pop_front() {
            if !self.needs_download(&file)? {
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
        let total = usize::try_from(file.size)
            .map_err(|_| FolderError::Data(format!("文件大小不对：{}", file.size)))?;
        let mut data = vec![0u8; total];

        for (position, block) in file.blocks.iter().enumerate() {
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
                block_no: i32::try_from(position).unwrap_or(0),
            };
            self.conn
                .write_frame(MessageType::Request, &request.encode_to_vec())?;

            let payload = self.wait_response(id)?;
            if payload.len() != block.size as usize {
                return Err(FolderError::Data(format!(
                    "{} 的块 {position}：{} 字节，应为 {}",
                    file.name,
                    payload.len(),
                    block.size
                )));
            }
            let digest: [u8; 32] = Sha256::digest(&payload).into();
            if digest.as_slice() != block.hash.as_slice() {
                return Err(FolderError::Data(format!(
                    "{} 的块 {position} 哈希不对",
                    file.name
                )));
            }
            let start = usize::try_from(block.offset).unwrap_or(0);
            data[start..start + payload.len()].copy_from_slice(&payload);
        }

        self.write_local(file, &data)
    }

    fn wait_response(&mut self, id: i32) -> Result<Vec<u8>, FolderError> {
        loop {
            let frame = self.conn.read_frame()?;
            match frame.message_type {
                MessageType::Response => {
                    let response = Response::decode(frame.payload.as_slice())?;
                    if response.id != id {
                        continue;
                    }
                    if response.code != ErrorCode::NoError as i32 {
                        return Err(FolderError::Data(format!(
                            "对端拒绝请求 {id}：错误码 {}",
                            response.code
                        )));
                    }
                    return Ok(response.data);
                }
                MessageType::Request => self.serve_request(&frame.payload)?,
                MessageType::Index | MessageType::IndexUpdate => self.handle(&frame)?,
                MessageType::Ping => {
                    self.conn.write_frame(MessageType::Ping, &Ping {}.encode_to_vec())?;
                }
                MessageType::Close => {
                    return Err(FolderError::Other("对端在等回答时关闭了连接".to_owned()));
                }
                _ => {}
            }
        }
    }

    fn write_local(&self, file: &FileInfo, data: &[u8]) -> Result<(), FolderError> {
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

        {
            let mut out = File::create(&temp)?;
            out.write_all(data)?;
            out.flush()?;
        }

        let when = SystemTime::UNIX_EPOCH
            + Duration::new(
                u64::try_from(file.modified_s).unwrap_or(0),
                u32::try_from(file.modified_ns.max(0)).unwrap_or(0),
            );
        {
            let handle = std::fs::OpenOptions::new().write(true).open(&temp)?;
            handle.set_modified(when)?;
        }

        std::fs::rename(&temp, &target)?;

        let meta = std::fs::metadata(&target)?;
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
    fn tick(&mut self) -> Result<(), FolderError> {
        let changed = scan::scan(&self.root, &self.store, self.own)?;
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