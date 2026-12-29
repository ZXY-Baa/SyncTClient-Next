//! 本地扫描：把新增、改动、删掉的文件写进本地索引，返回要通告的条目。

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use stc_protocol::DeviceId;
use stc_protocol::block_list::hash_blocks;
use stc_protocol::messages::{BlockInfo, FileInfo, FileInfoType};
use stc_protocol::version_vector::VersionVector;

use crate::FolderError;
use crate::store::IndexStore;

/// 扫描 `root`，把变化写进 `store`，返回变了的东西（按序号升序）。
pub fn scan(root: &Path, store: &IndexStore, own: DeviceId) -> Result<Vec<FileInfo>, FolderError> {
    scan_with_skip_and_probe(root, store, own, &HashSet::new(), &|_| None)
}

/// 同 `scan`；但 `skip_deletion` 里的名字即使磁盘上不在也不算删除
/// （换版本时「删旧占位符 → 建新占位符」中间那个窗口）。
pub fn scan_with_skip(
    root: &Path,
    store: &IndexStore,
    own: DeviceId,
    skip_deletion: &HashSet<String>,
) -> Result<Vec<FileInfo>, FolderError> {
    scan_with_skip_and_probe(root, store, own, skip_deletion, &|_| None)
}

/// 同 `scan_with_skip`；另外允许调用方对“要读内容才知道有没有变化”的文件做一次探测。
///
/// `probe(name)` 返回：
/// - `Some(false)`：这是**未完整水合**的占位符 —— 不能读它的内容，否则会触发
///   `FETCH_DATA`；而扫描跑在引擎线程里，水合回调也要引擎线程处理，会自锁。
/// - `Some(true)`：完整水合的占位符（内容都在本地，可以安全读，比如本地修改）。
/// - `None`：普通本地文件。
///
/// 占位符改名/移动由引擎在扫描前用 FileIdentity 对账处理；这里只负责不踩水合。
pub fn scan_with_skip_and_probe(
    root: &Path,
    store: &IndexStore,
    own: DeviceId,
    skip_deletion: &HashSet<String>,
    probe: &dyn Fn(&str) -> Option<bool>,
) -> Result<Vec<FileInfo>, FolderError> {
    let mut changed = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (name, path, is_dir) in walk(root)? {
        seen.insert(name.clone());

        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };

        if is_dir {
            let known = store.local(&name)?;
            if let Some(k) = &known {
                if !k.deleted && k.r#type == FileInfoType::Directory as i32 {
                    continue;
                }
            }
            let (modified_s, modified_ns) = split_time(meta.modified().unwrap_or(UNIX_EPOCH));
            let mut version = previous_version(&known, store, &name).unwrap_or_default();
            version.bump(own.short_id());
            let file = FileInfo {
                name: name.clone(),
                r#type: FileInfoType::Directory as i32,
                modified_s,
                modified_ns,
                modified_by: own.short_id(),
                version: Some(version.to_proto()),
                sequence: store.next_sequence()?,
                no_permissions: true,
                permissions: 0,
                ..Default::default()
            };
            store.put_local(&file)?;
            changed.push(file);
            continue;
        }

        let size = meta.len();
        let (modified_s, modified_ns) = split_time(meta.modified().unwrap_or(UNIX_EPOCH));

        let known = store.local(&name)?;
        if let Some(k) = &known {
            if !k.deleted
                && k.size == size as i64
                && k.modified_s == modified_s
                && k.modified_ns == modified_ns
            {
                continue;
            }
        }

        if probe(&name) == Some(false) {
            // 未完整水合的占位符：不读内容（见函数文档）。
            continue;
        }

        let reader = File::open(&path)?;
        let blocks = hash_blocks(reader, size)?;

        let mut version = previous_version(&known, store, &name).unwrap_or_default();
        version.bump(own.short_id());

        let file = FileInfo {
            name: name.clone(),
            r#type: FileInfoType::File as i32,
            size: size as i64,
            modified_s,
            modified_ns,
            modified_by: own.short_id(),
            version: Some(version.to_proto()),
            sequence: store.next_sequence()?,
            blocks: blocks
                .blocks
                .iter()
                .map(|b| BlockInfo {
                    hash: b.hash.to_vec(),
                    offset: b.offset as i64,
                    size: b.size as i32,
                })
                .collect(),
            blocks_hash: blocks.blocks_hash.to_vec(),
            block_size: blocks.block_size as i32,
            deleted: false,
            invalid: false,
            no_permissions: true,
            permissions: 0,
            symlink_target: Vec::new(),
            previous_blocks_hash: Vec::new(),
            encrypted: Vec::new(),
        };

        store.put_local(&file)?;
        changed.push(file);
    }

    // 本地删掉的文件（索引里有、磁盘上没有了）
    for known in store.all_local()? {
        if known.deleted || seen.contains(&known.name) || skip_deletion.contains(&known.name) {
            continue;
        }

        let mut version = known
            .version
            .as_ref()
            .map(VersionVector::from_proto)
            .unwrap_or_default();
        version.bump(own.short_id());
        let (modified_s, _) = split_time(SystemTime::now());

        let file = FileInfo {
            name: known.name.clone(),
            r#type: known.r#type,
            deleted: true,
            modified_s,
            modified_by: own.short_id(),
            version: Some(version.to_proto()),
            sequence: store.next_sequence()?,
            no_permissions: true,
            ..Default::default()
        };

        store.put_local(&file)?;
        changed.push(file);
    }

    changed.sort_by_key(|f| f.sequence);
    Ok(changed)
}

/// 列出同步根下的文件相对路径（和扫描一样跳过 `.stfolder` / `.stversions`）。
pub fn list_file_names(root: &Path) -> Result<Vec<String>, FolderError> {
    Ok(walk(root)?
        .into_iter()
        .filter(|(_, _, is_dir)| !*is_dir)
        .map(|(name, _, _)| name)
        .collect())
}

fn previous_version(known: &Option<FileInfo>, store: &IndexStore, name: &str) -> Option<VersionVector> {
    if let Some(k) = known {
        if let Some(v) = &k.version {
            return Some(VersionVector::from_proto(v));
        }
    }
    if let Ok(Some(peer)) = store.peer(name) {
        if let Some(v) = &peer.version {
            return Some(VersionVector::from_proto(v));
        }
    }
    None
}

/// 秒 + 秒内纳秒。
pub(crate) fn split_time(time: SystemTime) -> (i64, i32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as i32),
        Err(_) => (0, 0),
    }
}

fn walk(root: &Path) -> Result<Vec<(String, PathBuf, bool)>, FolderError> {
    let mut out = Vec::new();
    walk_dir(root, root, &mut out)?;
    Ok(out)
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf, bool)>,
) -> Result<(), FolderError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().into_owned();

        if file_type.is_dir() {
            if name == ".stfolder" || name == ".stversions" {
                continue;
            }
            out.push((relative_name(root, &path)?, path.clone(), true));
            walk_dir(root, &path, out)?;
        } else if file_type.is_file() {
            out.push((relative_name(root, &path)?, path, false));
        }
    }
    Ok(())
}

fn relative_name(root: &Path, path: &Path) -> Result<String, FolderError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|e| FolderError::Other(e.to_string()))?;
    Ok(relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stc-folder-scan-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("root")).unwrap();
        dir
    }

    #[test]
    fn scan_sees_new_modified_and_deleted_files() {
        let dir = temp_dir("lifecycle");
        let root = dir.join("root");
        let store = IndexStore::open(&dir.join("index.db")).unwrap();
        let own = DeviceId::from_bytes([7u8; 32]);

        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/c.txt"), b"nested").unwrap();

        let changed = scan(&root, &store, own).unwrap();
        assert_eq!(changed.len(), 3);
        assert!(changed.iter().any(|f| f.name == "sub"));
        let a = changed.iter().find(|f| f.name == "a.txt").unwrap();
        assert_eq!(a.size, 5);
        assert_eq!(a.blocks.len(), 1);
        assert_eq!(a.blocks_hash.len(), 32);
        // 序号按目录列举顺序分配（各平台不一样），只要三个条目各得 1、2、3 之一即可。
        let mut sequences: Vec<i64> = changed.iter().map(|f| f.sequence).collect();
        sequences.sort_unstable();
        assert_eq!(sequences, vec![1, 2, 3]);
        assert!(changed.iter().any(|f| f.name == "sub/c.txt"));

        // 没变 → 没有变化
        assert!(scan(&root, &store, own).unwrap().is_empty());

        // 改了内容（同样的字节数，所以显式换掉修改时间）
        std::fs::write(root.join("a.txt"), b"HELLO").unwrap();
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().write(true).open(root.join("a.txt")).unwrap();
            file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_890)).unwrap();
            let _ = file.write_all(b"");
        }

        let changed = scan(&root, &store, own).unwrap();
        assert_eq!(changed.len(), 1);
        let a2 = &changed[0];
        assert_eq!(a2.name, "a.txt");
        assert!(a2.sequence > a.sequence);
        let v1 = VersionVector::from_proto(a.version.as_ref().unwrap());
        let v2 = VersionVector::from_proto(a2.version.as_ref().unwrap());
        assert_eq!(v2.compare(&v1), stc_protocol::version_vector::VersionOrder::Newer);

        // 删掉
        std::fs::remove_file(root.join("sub/c.txt")).unwrap();
        let changed = scan(&root, &store, own).unwrap();
        assert_eq!(changed.len(), 1);
        assert!(changed[0].deleted);
        assert_eq!(changed[0].name, "sub/c.txt");
    }

    #[test]
    fn probe_skips_unhydrated_placeholder_content() {
        let dir = temp_dir("probe");
        let root = dir.join("root");
        let store = IndexStore::open(&dir.join("index.db")).unwrap();
        let own = DeviceId::from_bytes([7u8; 32]);

        std::fs::write(root.join("p.txt"), b"placeholder-content").unwrap();
        let is_placeholder = |name: &str| (name == "p.txt").then_some(false);
        let changed =
            scan_with_skip_and_probe(&root, &store, own, &HashSet::new(), &is_placeholder).unwrap();
        assert!(changed.is_empty(), "未完整水合的占位符不应被读取/通告");
        assert!(store.local("p.txt").unwrap().is_none());

        // 完整水合的占位符内容都在本地，可以安全读（例如本地修改）。
        let changed =
            scan_with_skip_and_probe(&root, &store, own, &HashSet::new(), &|_| Some(true)).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].name, "p.txt");
    }
}
