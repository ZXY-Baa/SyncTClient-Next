//! BEP 的 protobuf 消息（用 prost 的 derive 手写，字段号照 BEP v1）。
//!
//! 数值和字段号是线格式的一部分，不能改。这里只放当前用到的消息；
//! 以后照同一个 `bep.proto` 往上加。

use prost::Message;

/// Hello：TLS 之后、任何认证之前交换的那条（不是普通的帧）。
#[derive(Clone, PartialEq, Message)]
pub struct Hello {
    #[prost(string, tag = "1")]
    pub device_name: String,
    #[prost(string, tag = "2")]
    pub client_name: String,
    #[prost(string, tag = "3")]
    pub client_version: String,
    #[prost(int32, tag = "4")]
    pub num_connections: i32,
    #[prost(int64, tag = "5")]
    pub timestamp: i64,
}

/// 普通帧的头部。
#[derive(Clone, PartialEq, Message)]
pub struct Header {
    #[prost(enumeration = "MessageType", tag = "1")]
    pub r#type: i32,
    #[prost(enumeration = "MessageCompression", tag = "2")]
    pub compression: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum MessageType {
    ClusterConfig = 0,
    Index = 1,
    IndexUpdate = 2,
    Request = 3,
    Response = 4,
    DownloadProgress = 5,
    Ping = 6,
    Close = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum MessageCompression {
    None = 0,
    Lz4 = 1,
}

/// 建立连接后双方互发：我共享哪些文件夹、里面有哪些设备。
#[derive(Clone, PartialEq, Message)]
pub struct ClusterConfig {
    #[prost(message, repeated, tag = "1")]
    pub folders: Vec<Folder>,
    #[prost(bool, tag = "2")]
    pub secondary: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct Folder {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub label: String,
    #[prost(enumeration = "FolderType", tag = "3")]
    pub r#type: i32,
    #[prost(enumeration = "FolderStopReason", tag = "7")]
    pub stop_reason: i32,
    #[prost(message, repeated, tag = "16")]
    pub devices: Vec<Device>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Device {
    #[prost(bytes = "vec", tag = "1")]
    pub id: Vec<u8>,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, repeated, tag = "3")]
    pub addresses: Vec<String>,
    #[prost(enumeration = "Compression", tag = "4")]
    pub compression: i32,
    #[prost(string, tag = "5")]
    pub cert_name: String,
    #[prost(int64, tag = "6")]
    pub max_sequence: i64,
    #[prost(bool, tag = "7")]
    pub introducer: bool,
    #[prost(uint64, tag = "8")]
    pub index_id: u64,
    #[prost(bool, tag = "9")]
    pub skip_introduction_removals: bool,
    #[prost(bytes = "vec", tag = "10")]
    pub encryption_password_token: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum FolderType {
    SendReceive = 0,
    SendOnly = 1,
    ReceiveOnly = 2,
    ReceiveEncrypted = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum FolderStopReason {
    Running = 0,
    Paused = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum Compression {
    Metadata = 0,
    Never = 1,
    Always = 2,
}

/// Ping 是空消息。
#[derive(Clone, PartialEq, Message)]
pub struct Ping {}

#[derive(Clone, PartialEq, Message)]
pub struct Close {
    #[prost(string, tag = "1")]
    pub reason: String,
}
// ---------------------------------------------------------------- Index

#[derive(Clone, PartialEq, Message)]
pub struct Index {
    #[prost(string, tag = "1")]
    pub folder: String,
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<FileInfo>,
    #[prost(int64, tag = "3")]
    pub last_sequence: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct IndexUpdate {
    #[prost(string, tag = "1")]
    pub folder: String,
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<FileInfo>,
    #[prost(int64, tag = "3")]
    pub last_sequence: i64,
    #[prost(int64, tag = "4")]
    pub prev_sequence: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct FileInfo {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int64, tag = "3")]
    pub size: i64,
    #[prost(int64, tag = "5")]
    pub modified_s: i64,
    #[prost(uint64, tag = "12")]
    pub modified_by: u64,
    #[prost(message, optional, tag = "9")]
    pub version: Option<Vector>,
    #[prost(int64, tag = "10")]
    pub sequence: i64,
    #[prost(message, repeated, tag = "16")]
    pub blocks: Vec<BlockInfo>,
    #[prost(bytes = "vec", tag = "17")]
    pub symlink_target: Vec<u8>,
    #[prost(bytes = "vec", tag = "18")]
    pub blocks_hash: Vec<u8>,
    #[prost(bytes = "vec", tag = "20")]
    pub previous_blocks_hash: Vec<u8>,
    #[prost(bytes = "vec", tag = "19")]
    pub encrypted: Vec<u8>,
    #[prost(enumeration = "FileInfoType", tag = "2")]
    pub r#type: i32,
    #[prost(uint32, tag = "4")]
    pub permissions: u32,
    #[prost(int32, tag = "11")]
    pub modified_ns: i32,
    #[prost(int32, tag = "13")]
    pub block_size: i32,
    #[prost(bool, tag = "6")]
    pub deleted: bool,
    #[prost(bool, tag = "7")]
    pub invalid: bool,
    #[prost(bool, tag = "8")]
    pub no_permissions: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum FileInfoType {
    File = 0,
    Directory = 1,
    SymlinkFile = 2,
    SymlinkDirectory = 3,
    Symlink = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct BlockInfo {
    #[prost(bytes = "vec", tag = "3")]
    pub hash: Vec<u8>,
    #[prost(int64, tag = "1")]
    pub offset: i64,
    #[prost(int32, tag = "2")]
    pub size: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Vector {
    #[prost(message, repeated, tag = "1")]
    pub counters: Vec<Counter>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Counter {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(uint64, tag = "2")]
    pub value: u64,
}

// ---------------------------------------------------------------- Request / Response

#[derive(Clone, PartialEq, Message)]
pub struct Request {
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(string, tag = "2")]
    pub folder: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(int64, tag = "4")]
    pub offset: i64,
    #[prost(int32, tag = "5")]
    pub size: i32,
    #[prost(bytes = "vec", tag = "6")]
    pub hash: Vec<u8>,
    #[prost(bool, tag = "7")]
    pub from_temporary: bool,
    #[prost(int32, tag = "9")]
    pub block_no: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Response {
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
    #[prost(enumeration = "ErrorCode", tag = "3")]
    pub code: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum ErrorCode {
    NoError = 0,
    Generic = 1,
    NoSuchFile = 2,
    InvalidFile = 3,
}