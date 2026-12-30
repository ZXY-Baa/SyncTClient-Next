//! Windows Cloud Files（CFAPI）适配器。
//!
//! 这条代码只在 Windows 上编译；其它平台上的 `stc-winfs` 是个空壳。

pub mod config;
pub mod paths;

#[cfg(windows)]
pub mod autostart;
#[cfg(windows)]
pub mod cfapi;
#[cfg(windows)]
pub mod host;
#[cfg(windows)]
pub mod instance;
#[cfg(windows)]
pub mod logging;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod watcher;
#[cfg(windows)]
pub mod winrt_reg;

#[cfg(windows)]
pub use host::CfHost;
