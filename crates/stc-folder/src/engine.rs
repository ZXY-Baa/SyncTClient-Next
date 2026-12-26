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
    Close, ClusterConfig, Device, ErrorCode, FileInfo, FileInfoType, Folder, FolderType, Index,
    IndexUpdate, MessageType, Ping, Request, Response, Vector,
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
    closing: bool,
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
        }
    }

    /// 握手之后的整段流程。
    pub fn run(&mut self, duration: Duration) -> Result<SyncReport, FolderError> {
        // 读超时调短：超时不是错误，是看一眼本地有没有变化的时机。
        let _ = self.conn.set_read_timeout(Duration::from_millis(1000));

        // 1. 扫一遍本地（新建的条目拿序号）
        let initial = scan::scan(&self.root, &self.store, self.own)?;
        let our_index_id = self.store.index_id()?;
        let our_max = self.store.last_sequence()?;
        println!(
            "[扫描] {} 个本地变化，索引 ID {our_index_id}，最大序号 {our_max}",
            initial.len()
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
                    self.tick()?;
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
                Decision::Download => self.queue.push_back(file.clone()),
                Decision::Conflict => self.resolve_conflict(file)?,
            }
        }
        Ok(())
    }

    /// 并发版本（两边同时改了）：跟 Syncthing 一样——
    /// 修改时间较新的赢（相同再按版本向量比）。
    /// 赢的一方把自己的向量和对方合并后通告；输的一方把本地文件复制成
    /// 冲突副本，接受赢的版本。
    fn resolve_conflict(&mut self, file: &FileInfo) -> Result<(), FolderError> {
        let Some(local) = self.store.local(&file.name)? else {
            self.queue.push_back(file.clone());
            return Ok(());
        };

        if wins_conflict(&local, file) {
            let merged = merge_versions(local.version.as_ref(), file.version.as_ref());
            let mut updated = local.clone();
            updated.version = Some(merged);
            updated.sequence = self.store.next_sequence()?;
            self.store.put_local(&updated)?;
            println!(
                "[冲突] {}：本地版本胜出（修改时间更新），合并版本向量并通告",
                file.name
            );
            self.announce(vec![updated])?;
        } else {
            match self.make_conflict_copy(&file.name) {
                Ok(Some(copy)) => println!("[冲突] {}：本地版本复制成 {copy}", file.name),
                Ok(None) => println!("[冲突] {}：本地没有内容", file.name),
                Err(e) => println!("[冲突] {}：副本写不出来（{e}）", file.name),
            }
            let mut incoming = file.clone();
            incoming.version = Some(merge_versions(local.version.as_ref(), file.version.as_ref()));
            println!("[冲突] {}：采用对端的版本", file.name);
            self.queue.push_back(incoming);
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