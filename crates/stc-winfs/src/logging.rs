//! 后台运行的日志文件支持：把当前进程的 stdout/stderr 重定向到追加写入的文件。
//!
//! 只在 `--background` 下启用（控制台会被隐藏）；前台模式仍直接输出到控制台。
//! 通过 `SetStdHandle` 重定向标准句柄，因此 `println!` / `eprintln!`（包括引擎、托盘等
//! 模块）都会进入同一个日志文件，不需要改动各模块的输出代码。

use std::ffi::OsStr;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_ALWAYS,
};
use windows::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows::core::PCWSTR;

/// 启动时日志达到这个大小就先轮转成 `<日志>.old`（只保留一份旧日志）。
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// 持有后台日志文件句柄；程序退出前一直保持打开，Drop 时关闭。
pub struct BackgroundLog {
    handle: HANDLE,
    path: PathBuf,
}

impl BackgroundLog {
    /// 日志文件的实际绝对路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BackgroundLog {
    fn drop(&mut self) {
        // 先刷新还在缓冲里的输出，再关闭句柄。
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 按优先级给后台模式选默认日志路径：
/// - 配置文件模式：`<配置文件绝对路径>.log`；
/// - 旧单文件夹 CLI：`<状态目录绝对路径>\stc-mount.log`；
/// - 两者都没有：返回 `None`（此时必须显式给 `--log-file`）。
#[must_use]
pub fn default_log_path(config: Option<&Path>, state_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(config) = config {
        let absolute = std::path::absolute(config).ok()?;
        let mut name = absolute.into_os_string();
        name.push(".log");
        return Some(PathBuf::from(name));
    }
    if let Some(dir) = state_dir {
        return Some(std::path::absolute(dir).ok()?.join("stc-mount.log"));
    }
    None
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建日志目录失败（{}）：{e}", parent.display()))?;
        }
    }
    Ok(())
}

/// 启动时若 `path` 已有 `max_bytes` 或更大，就把它改名为 `<path>.old`（覆盖旧的 `.old`）。
/// 文件不存在、未达阈值或改名失败时不删除原日志，由调用方决定是否继续追加。
fn rotate_if_needed(path: &Path, max_bytes: u64) -> std::io::Result<bool> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if metadata.len() < max_bytes {
        return Ok(false);
    }
    let old = rotated_path(path);
    match std::fs::remove_file(&old) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::rename(path, old)?;
    Ok(true)
}

/// 安装自启前检查显式指定的日志路径：父目录能创建、文件能以追加方式打开。
pub fn check_writable(path: &Path) -> Result<(), String> {
    let absolute = std::path::absolute(path)
        .map_err(|e| format!("日志路径不对（{}）：{e}", path.display()))?;
    ensure_parent(&absolute)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&absolute)
        .map_err(|e| format!("后台日志不可写（{}）：{e}", absolute.display()))?;
    Ok(())
}

/// 打开 `path`（追加写入）并把 stdout/stderr 都重定向过去。
pub fn redirect_to_file(path: &Path) -> Result<BackgroundLog, String> {
    let absolute = std::path::absolute(path)
        .map_err(|e| format!("日志路径不对（{}）：{e}", path.display()))?;
    ensure_parent(&absolute)?;
    let rotation_notice = match rotate_if_needed(&absolute, MAX_LOG_BYTES) {
        Ok(true) => Some(format!(
            "[日志] 旧日志已轮转到 {}",
            rotated_path(&absolute).display()
        )),
        Ok(false) => None,
        Err(e) => Some(format!("[日志] 轮转旧日志失败，继续追加：{e}")),
    };
    let wide: Vec<u16> = OsStr::new(&absolute)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_APPEND_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|e| format!("打开后台日志失败（{}）：{e}", absolute.display()))?;

    if let Err(e) = unsafe { SetStdHandle(STD_OUTPUT_HANDLE, handle) } {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(format!("重定向标准输出失败（{}）：{e}", absolute.display()));
    }
    if let Err(e) = unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) } {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(format!("重定向标准错误失败（{}）：{e}", absolute.display()));
    }
    if let Some(notice) = rotation_notice {
        eprintln!("{notice}");
    }
    Ok(BackgroundLog {
        handle,
        path: absolute,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_log_path_prefers_config_then_state_dir() {
        let base = std::env::temp_dir().join("stc-logging-unit-test");
        let config = base.join("config.conf");
        let state = base.join("state");
        let config_log = default_log_path(Some(&config), Some(&state)).expect("配置模式应有默认日志");
        assert_eq!(config_log, base.join("config.conf.log"));
        let legacy_log = default_log_path(None, Some(&state)).expect("旧 CLI 应有默认日志");
        assert_eq!(legacy_log, state.join("stc-mount.log"));
        assert_eq!(default_log_path(None, None), None);
    }

    #[test]
    fn default_log_path_handles_relative_config() {
        let config = Path::new("relative.conf");
        let log = default_log_path(Some(config), None).expect("相对配置也应能推导日志路径");
        assert!(log.is_absolute());
        assert!(log.ends_with("relative.conf.log"));
    }

    #[test]
    fn rotation_keeps_one_old_log_and_skips_small_files() {
        let dir = std::env::temp_dir().join(format!(
            "stc-logging-rotate-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("sync.log");
        let old = rotated_path(&log);
        std::fs::write(&log, b"0123456789").unwrap();
        std::fs::write(&old, b"older").unwrap();
        assert!(rotate_if_needed(&log, 10).unwrap());
        assert!(!log.exists());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "0123456789");

        std::fs::write(&log, b"tiny").unwrap();
        assert!(!rotate_if_needed(&log, 100).unwrap());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "tiny");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "0123456789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_writable_creates_parent_and_rejects_directory() {
        let dir = std::env::temp_dir().join(format!(
            "stc-logging-check-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("logs").join("sync.log");
        check_writable(&log).expect("新日志路径应可写");
        assert!(log.exists());
        let as_dir = dir.join("a-directory");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(check_writable(&as_dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
