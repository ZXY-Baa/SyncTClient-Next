//! 把一个文件夹挂成 Windows Cloud Files 同步根：对端的文件是占位符，
//! 读的时候（FETCH_DATA）才把块要回来。
//!
//! 用法：
//!   stc-mount --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录>
//!            [--label <标签>] [--expect <DeviceId>] [--seconds <N>]
//!
//! `--seconds` 不给或给 0 就一直跑（Ctrl+C 结束）。

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    windows_main()
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("stc-mount 只能在 Windows 上运行（Cloud Files 是 Windows 的 API）");
    ExitCode::from(2)
}

#[cfg(windows)]
fn windows_main() -> ExitCode {
    use std::path::PathBuf;
    use std::time::Duration;

    use stc_folder::engine::FolderSync;
    use stc_folder::store::IndexStore;
    use stc_identity::DeviceIdentity;
    use stc_protocol::DeviceId;
    use stc_transport::connect;
    use stc_winfs::cfapi;
    use stc_winfs::CfHost;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut addr = None;
    let mut dir = None;
    let mut folder = None;
    let mut path = None;
    let mut label: Option<String> = None;
    let mut expected: Option<DeviceId> = None;
    let mut seconds: u64 = 0;

    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        let value = args.get(i + 1).cloned();
        match (key, value) {
            ("--addr", Some(v)) => {
                addr = Some(v);
                i += 2;
            }
            ("--dir", Some(v)) => {
                dir = Some(PathBuf::from(v));
                i += 2;
            }
            ("--folder", Some(v)) => {
                folder = Some(v);
                i += 2;
            }
            ("--path", Some(v)) => {
                path = Some(PathBuf::from(v));
                i += 2;
            }
            ("--label", Some(v)) => {
                label = Some(v);
                i += 2;
            }
            ("--expect", Some(v)) => {
                match v.parse::<DeviceId>() {
                    Ok(id) => expected = Some(id),
                    Err(e) => {
                        eprintln!("DeviceId 不对：{e}");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            ("--seconds", Some(v)) => {
                match v.parse::<u64>() {
                    Ok(n) => seconds = n,
                    Err(_) => {
                        eprintln!("--seconds 不是数字");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            _ => {
                eprintln!("听不懂的参数：{key}");
                return ExitCode::from(2);
            }
        }
    }

    let (Some(addr), Some(dir), Some(folder), Some(path)) = (addr, dir, folder, path) else {
        eprintln!(
            "用法：stc-mount --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录> [--label <标签>] [--expect <DeviceId>] [--seconds <N>]"
        );
        return ExitCode::from(2);
    };
    let label = label.unwrap_or_else(|| folder.clone());

    let identity = match DeviceIdentity::load_or_generate(&dir) {
        Ok(identity) => identity,
        Err(e) => {
            eprintln!("身份失败：{e}");
            return ExitCode::from(1);
        }
    };

    let store = match IndexStore::open(&dir.join(format!("index-{folder}.db"))) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("索引库失败：{e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = std::fs::create_dir_all(&path) {
        eprintln!("建目录失败：{e}");
        return ExitCode::from(1);
    }
    let root = match std::path::absolute(&path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("路径不对：{e}");
            return ExitCode::from(1);
        }
    };

    let conn = match connect(&addr, &identity, expected) {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!("连接失败：{e}");
            return ExitCode::from(1);
        }
    };
    println!("本机 DeviceId: {}", identity.device_id());
    println!("对端 DeviceId: {}", conn.device_id());

    // 注册并连上同步根。
    if let Err(e) = cfapi::register_sync_root(
        &root,
        env!("CARGO_PKG_VERSION"),
        identity.device_id().as_bytes(),
    ) {
        eprintln!("注册同步根失败：{e}");
        return ExitCode::from(1);
    }
    let mount = match cfapi::connect_sync_root(&root) {
        Ok(mount) => mount,
        Err(e) => {
            eprintln!("连接同步根失败：{e}");
            cfapi::unregister_sync_root(&root);
            return ExitCode::from(1);
        }
    };
    println!("同步根已挂上：{}", root.display());

    let mut host = CfHost::new(root.clone(), mount.key, mount.state.clone(), mount.events);
    let mut sync = FolderSync::new(conn, store, &folder, &label, &root, identity.device_id());
    sync.enable_placeholder_mode();

    let duration = if seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(seconds))
    };

    let result = sync.run_mount(&mut host, Duration::from_millis(200), duration);

    // 收尾：断开连接，撤掉同步根。
    cfapi::disconnect_sync_root(mount.key);
    cfapi::unregister_sync_root(&root);
    println!("同步根已断开");

    match result {
        Ok(report) => {
            println!(
                "结束：占位符 {} 个，水合 {} 次，下载 {} 个文件，应答 {} 次块请求，发出 {} 次 IndexUpdate",
                report.placeholders,
                report.hydrations,
                report.downloaded,
                report.served,
                report.updates_sent
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("同步失败：{e}");
            ExitCode::from(1)
        }
    }
}