//! 文件夹：索引（SQLite）、本地扫描、同步引擎。

pub mod engine;
pub mod scan;
pub mod store;

use std::fmt;

use stc_transport::TransportError;

/// 文件夹相关错误。
#[derive(Debug)]
pub enum FolderError {
    Io(std::io::Error),
    Sql(rusqlite::Error),
    Protocol(prost::DecodeError),
    Transport(TransportError),
    Random(getrandom::Error),
    BadPath(String),
    Data(String),
    Other(String),
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "读写失败：{e}"),
            Self::Sql(e) => write!(f, "索引库失败：{e}"),
            Self::Protocol(e) => write!(f, "消息解不开：{e}"),
            Self::Transport(e) => write!(f, "{e}"),
            Self::Random(e) => write!(f, "取随机数失败：{e}"),
            Self::BadPath(e) => write!(f, "路径不对：{e}"),
            Self::Data(e) => write!(f, "数据不对：{e}"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FolderError {}

impl From<std::io::Error> for FolderError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rusqlite::Error> for FolderError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

impl From<prost::DecodeError> for FolderError {
    fn from(e: prost::DecodeError) -> Self {
        Self::Protocol(e)
    }
}

impl From<TransportError> for FolderError {
    fn from(e: TransportError) -> Self {
        Self::Transport(e)
    }
}

impl From<getrandom::Error> for FolderError {
    fn from(e: getrandom::Error) -> Self {
        Self::Random(e)
    }
}