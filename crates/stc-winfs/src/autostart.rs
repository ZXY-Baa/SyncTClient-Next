//! Windows 开机自启：当前用户 Run 注册表项 + 隐藏控制台窗口。
//!
//! 只写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的一个值，不需要管理员权限；
//! 卸载只删这个值，不动其它启动项。

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, SW_HIDE, ShowWindow};
use windows::core::PCWSTR;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "SyncTClientNext";

fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 写入开机自启命令（覆盖同名旧值）。
pub fn install(command: &str) -> Result<(), String> {
    let subkey = wide_nul(RUN_KEY);
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != WIN32_ERROR(0) {
        return Err(format!(
            "打开开机自启注册表项失败（错误码 {}）",
            status.0
        ));
    }

    let name = wide_nul(VALUE_NAME);
    let data = wide_nul(command);
    // REG_SZ 的数据是 UTF-16LE，包含结尾 NUL。
    let bytes = unsafe {
        std::slice::from_raw_parts(
            data.as_ptr().cast::<u8>(),
            data.len() * std::mem::size_of::<u16>(),
        )
    };
    let result = unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if result != WIN32_ERROR(0) {
        return Err(format!("写入开机自启项失败（错误码 {}）", result.0));
    }
    Ok(())
}

/// 删除开机自启项；返回之前是否存在（不存在也视为成功）。
pub fn uninstall() -> Result<bool, String> {
    let subkey = wide_nul(RUN_KEY);
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != WIN32_ERROR(0) {
        return Err(format!(
            "打开开机自启注册表项失败（错误码 {}）",
            status.0
        ));
    }

    let name = wide_nul(VALUE_NAME);
    let result = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if result == WIN32_ERROR(0) {
        Ok(true)
    } else if result == ERROR_FILE_NOT_FOUND {
        Ok(false)
    } else {
        Err(format!("删除开机自启项失败（错误码 {}）", result.0))
    }
}

/// 隐藏当前控制台窗口（给 `--background` / 开机自启动用），并返回给后台日志的自检说明。
pub fn hide_console_window() -> &'static str {
    let hwnd = unsafe { GetConsoleWindow() };
    if hwnd.0.is_null() {
        return "当前进程没有控制台窗口";
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    if unsafe { IsWindowVisible(hwnd).as_bool() } {
        "控制台窗口仍可见（隐藏失败）"
    } else {
        "控制台窗口已隐藏"
    }
}
