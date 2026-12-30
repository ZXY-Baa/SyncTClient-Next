//! 单实例保护：用 Windows 命名互斥量阻止同一个配置、文件夹、同步根或状态目录被重复挂载。
//!
//! 互斥量放在当前会话的 `Local\` 命名空间；进程退出（包括崩溃）时句柄自动关闭，
//! 不会留下需要手工清理的锁文件。

use std::path::Path;

use sha2::{Digest, Sha256};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

use crate::paths;

/// 持有命名互斥量句柄；Drop 时关闭。
pub struct InstanceGuard {
    handle: HANDLE,
    name: String,
}

impl InstanceGuard {
    /// 尝试获取名为 `name` 的互斥量；已有实例持有时返回 Err。
    pub fn acquire(name: &str) -> Result<Self, String> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .map_err(|e| format!("创建单实例互斥量失败：{e}"))?;
        // CreateMutexW 在对象已存在时仍返回有效句柄，但 GetLastError 会是 ERROR_ALREADY_EXISTS。
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(format!("已经有一个 SyncTClient Next 实例在运行（{name}）"));
        }
        Ok(Self {
            handle,
            name: name.to_owned(),
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 同一个配置文件的互斥量名（路径按规范化后的比较键哈希）。
#[must_use]
pub fn config_guard_name(config_path: &Path) -> String {
    format!(
        "Local\\SyncTClientNext!config!{}",
        short_hash(&paths::comparison_key(config_path))
    )
}

/// 同一个同步根（folder ID）的互斥量名。
#[must_use]
pub fn folder_guard_name(folder: &str) -> String {
    format!(
        "Local\\SyncTClientNext!folder!{}",
        short_hash(&folder.to_lowercase())
    )
}

/// 同一个同步根目录的互斥量名（跨配置、跨 folder ID 都阻止同时挂载）。
#[must_use]
pub fn root_guard_name(root: &Path) -> String {
    format!(
        "Local\\SyncTClientNext!root!{}",
        short_hash(&paths::comparison_key(root))
    )
}

/// 同一个身份/状态目录的互斥量名。
#[must_use]
pub fn state_guard_name(state_dir: &Path) -> String {
    format!(
        "Local\\SyncTClientNext!state!{}",
        short_hash(&paths::comparison_key(state_dir))
    )
}

fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_is_rejected_until_first_is_dropped() {
        let name = format!(
            "Local\\SyncTClientNext!test!{}",
            short_hash(&format!("{}-{:?}", std::process::id(), std::thread::current().id()))
        );
        let first = InstanceGuard::acquire(&name).expect("第一次应该成功");
        assert!(InstanceGuard::acquire(&name).is_err(), "第二次应被拒绝");
        let held = InstanceGuard::acquire(&name);
        assert!(held.is_err());
        drop(first);
        let again = InstanceGuard::acquire(&name).expect("第一个释放后应可再次获取");
        drop(again);
    }

    #[test]
    fn guard_names_normalize_paths_and_case() {
        let base = std::env::temp_dir().join("stc-instance-guard-test");
        let docs = base.join("Docs");
        let same = base.join("other").join("..").join("docs");
        assert_eq!(root_guard_name(&docs), root_guard_name(&same));
        assert_eq!(state_guard_name(&docs), state_guard_name(&same));
        assert_eq!(folder_guard_name("Docs"), folder_guard_name("docs"));
        assert_ne!(root_guard_name(&docs), state_guard_name(&docs));
        assert!(root_guard_name(&docs).contains("!root!"));
        assert!(state_guard_name(&docs).contains("!state!"));
        assert_eq!(
            config_guard_name(&base.join("Config.conf")),
            config_guard_name(&base.join("config.conf"))
        );
    }
}
