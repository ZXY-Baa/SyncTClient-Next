//! `stc-protocol`：BEP 的纯逻辑原语。
//!
//! 没有网络、没有磁盘、没有平台调用。这里的东西都可以用测试向量直接验证。

pub mod block_list;
pub mod device_id;
pub mod messages;
pub mod version_vector;
pub mod wire;

pub use block_list::{Block, BlockList, block_size_for, hash_blocks};
pub use device_id::{DeviceId, ParseDeviceIdError};
pub use version_vector::{VersionOrder, VersionVector};