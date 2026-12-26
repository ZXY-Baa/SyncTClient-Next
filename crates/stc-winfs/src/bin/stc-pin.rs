//! 设置/查询占位符的「固定」状态（等价于资源管理器的「始终保留在此设备上」）。
//!
//! 用法：stc-pin <路径> [pin|unpin|unspecified|status]

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    use stc_winfs::cfapi;
    use windows::Win32::Storage::CloudFilters::{
        CF_PIN_STATE_PINNED, CF_PIN_STATE_UNPINNED, CF_PIN_STATE_UNSPECIFIED,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path_text) = args.first() else {
        eprintln!("用法：stc-pin <路径> [pin|unpin|unspecified|status]");
        return ExitCode::from(2);
    };
    let path = std::path::Path::new(path_text);
    let action = args.get(1).map_or("status", String::as_str);

    match action {
        "status" => {
            println!(
                "{}: pinned={} hydrated={}",
                path.display(),
                cfapi::is_pinned(path),
                cfapi::is_hydrated(path)
            );
            ExitCode::SUCCESS
        }
        "hydrate" => match cfapi::hydrate_placeholder(path) {
            Ok(()) => {
                println!("CfHydratePlaceholder 已调用: {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("水合失败：{e}");
                ExitCode::from(1)
            }
        },
        state => {
            let pin_state = match state {
                "pin" => CF_PIN_STATE_PINNED,
                "unpin" => CF_PIN_STATE_UNPINNED,
                "unspecified" => CF_PIN_STATE_UNSPECIFIED,
                other => {
                    eprintln!("不认识的状态：{other}（pin|unpin|unspecified|status）");
                    return ExitCode::from(2);
                }
            };
            match cfapi::set_pin_state(path, pin_state) {
                Ok(()) => {
                    println!("{}: 现在 pinned={}", path.display(), cfapi::is_pinned(path));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("设置失败：{e}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("stc-pin 只能在 Windows 上运行");
    ExitCode::from(2)
}