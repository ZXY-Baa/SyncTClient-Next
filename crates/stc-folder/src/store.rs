//! 一个文件夹的索引库：SQLite（WAL）。
//!
//! 两张表：`files` 是本地索引（我们持有的内容，带自己的序号），
//! `peer_files` 是对端最近一次告诉我们它有的东西（按名字覆盖）。
//! 条目本身存成 protobuf 编码的 FileInfo。

use std::path::Path;

use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};
use stc_protocol::messages::FileInfo;

use crate::FolderError;

/// 一个文件夹的索引库。
pub struct IndexStore {
    conn: Connection,
}

impl IndexStore {
    /// 打开（没有就建）索引库。
    pub fn open(path: &Path) -> Result<Self, FolderError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS files (name TEXT PRIMARY KEY, sequence INTEGER NOT NULL, data BLOB NOT NULL);
             CREATE INDEX IF NOT EXISTS files_by_sequence ON files(sequence);
             CREATE TABLE IF NOT EXISTS peer_files (name TEXT PRIMARY KEY, data BLOB NOT NULL);",
        )?;
        Ok(Self { conn })
    }

    fn meta(&self, key: &str) -> Result<Option<String>, FolderError> {
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    /// 本机的索引 ID。第一次用时随机生成，之后不变。
    pub fn index_id(&self) -> Result<u64, FolderError> {
        if let Some(text) = self.meta("index_id")? {
            if let Ok(id) = text.parse::<u64>() {
                if id != 0 {
                    return Ok(id);
                }
            }
        }

        let mut bytes = [0u8; 8];
        getrandom::getrandom(&mut bytes)?;
        let mut id = u64::from_le_bytes(bytes);
        if id == 0 {
            id = 1;
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('index_id', ?1)",
            params![id.to_string()],
        )?;
        Ok(id)
    }

    /// 本地索引里最大的序号（没有就是 0）。
    pub fn max_sequence(&self) -> Result<i64, FolderError> {
        let max: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(sequence), 0) FROM files", [], |row| {
                row.get(0)
            })?;
        Ok(max)
    }

    /// 下一个序号。单调递增，靠 meta 里的高水位记着：
    /// 下载来的条目序号是 0，会把 `MAX(sequence)` 拉回去，不能靠它。
    pub fn next_sequence(&self) -> Result<i64, FolderError> {
        let next = self.last_sequence()? + 1;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('next_sequence', ?1)",
            params![next.to_string()],
        )?;
        Ok(next)
    }

    /// 已经分配过的最大序号（meta 高水位与现有条目的较大者）。
    pub fn last_sequence(&self) -> Result<i64, FolderError> {
        let stored: i64 = self
            .meta("next_sequence")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        Ok(stored.max(self.max_sequence()?))
    }

    /// 本地条目。
    pub fn local(&self, name: &str) -> Result<Option<FileInfo>, FolderError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT data FROM files WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()?;
        match blob {
            Some(bytes) => Ok(Some(FileInfo::decode(bytes.as_slice())?)),
            None => Ok(None),
        }
    }

    /// 写本地条目。
    pub fn put_local(&self, file: &FileInfo) -> Result<(), FolderError> {
        self.conn.execute(
            "INSERT INTO files (name, sequence, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET sequence = excluded.sequence, data = excluded.data",
            params![file.name, file.sequence, file.encode_to_vec()],
        )?;
        Ok(())
    }

    /// 序号大于 `after` 的本地条目，按序号升序。
    pub fn local_since(&self, after: i64) -> Result<Vec<FileInfo>, FolderError> {
        let mut statement = self.conn.prepare(
            "SELECT data FROM files WHERE sequence > ?1 ORDER BY sequence",
        )?;
        let rows = statement.query_map(params![after], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        })?;

        let mut result = Vec::new();
        for row in rows {
            let bytes = row?;
            result.push(FileInfo::decode(bytes.as_slice())?);
        }
        Ok(result)
    }

    /// 全部本地条目。
    pub fn all_local(&self) -> Result<Vec<FileInfo>, FolderError> {
        let mut statement = self.conn.prepare("SELECT data FROM files ORDER BY name")?;
        let rows = statement.query_map([], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        })?;

        let mut result = Vec::new();
        for row in rows {
            let bytes = row?;
            result.push(FileInfo::decode(bytes.as_slice())?);
        }
        Ok(result)
    }

    /// 记下对端的一条索引（按名字覆盖）。
    pub fn put_peer(&self, file: &FileInfo) -> Result<(), FolderError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO peer_files (name, data) VALUES (?1, ?2)",
            params![file.name, file.encode_to_vec()],
        )?;
        Ok(())
    }

    /// 对端索引里的某一条。
    pub fn peer(&self, name: &str) -> Result<Option<FileInfo>, FolderError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT data FROM peer_files WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()?;
        match blob {
            Some(bytes) => Ok(Some(FileInfo::decode(bytes.as_slice())?)),
            None => Ok(None),
        }
    }

    /// 清空对端的索引（收到一条 Index：全量替换）。
    pub fn clear_peer(&self) -> Result<(), FolderError> {
        self.conn.execute("DELETE FROM peer_files", [])?;
        Ok(())
    }

    /// 对端索引的全部条目。
    pub fn all_peer(&self) -> Result<Vec<FileInfo>, FolderError> {
        let mut statement = self.conn.prepare("SELECT data FROM peer_files ORDER BY name")?;
        let rows = statement.query_map([], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        })?;

        let mut result = Vec::new();
        for row in rows {
            let bytes = row?;
            result.push(FileInfo::decode(bytes.as_slice())?);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("stc-folder-store-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("index.db")
    }

    #[test]
    fn index_id_is_stable() {
        let db = temp_db("id");
        let store = IndexStore::open(&db).unwrap();
        let first = store.index_id().unwrap();
        assert_ne!(first, 0);
        assert_eq!(first, store.index_id().unwrap());

        let store = IndexStore::open(&db).unwrap();
        assert_eq!(first, store.index_id().unwrap());
    }

    #[test]
    fn local_and_peer_entries_round_trip() {
        let db = temp_db("roundtrip");
        let store = IndexStore::open(&db).unwrap();

        let file = FileInfo {
            name: "a/b.txt".to_owned(),
            size: 3,
            sequence: 1,
            deleted: false,
            ..Default::default()
        };
        store.put_local(&file).unwrap();
        assert_eq!(store.local("a/b.txt").unwrap().unwrap().size, 3);
        assert_eq!(store.max_sequence().unwrap(), 1);
        assert_eq!(store.local_since(0).unwrap().len(), 1);
        assert!(store.local_since(1).unwrap().is_empty());

        store.put_peer(&file).unwrap();
        assert_eq!(store.all_peer().unwrap().len(), 1);
        store.clear_peer().unwrap();
        assert!(store.all_peer().unwrap().is_empty());
    }
}