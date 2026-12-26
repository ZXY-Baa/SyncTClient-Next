//! 一个手工驱动的同步客户端：连上对端，同步一个文件夹，跑一会儿再退出。
//!
//! 用法：
//!   stc-sync --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录>
//!            [--label <标签>] [--expect <DeviceId>] [--seconds <N>]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use stc_folder::engine::FolderSync;
use stc_folder::store::IndexStore;
use stc_identity::DeviceIdentity;
use stc_protocol::DeviceId;
use stc_transport::connect;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut addr = None;
    let mut dir = None;
    let mut folder = None;
    let mut path = None;
    let mut label: Option<String> = None;
    let mut expected: Option<DeviceId> = None;
    let mut seconds: u64 = 30;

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
            "用法：stc-sync --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录> [--label <标签>] [--expect <DeviceId>] [--seconds <N>]"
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

    let db = dir.join(format!("index-{folder}.db"));
    let store = match IndexStore::open(&db) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("索引库失败：{e}");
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

    let mut sync = FolderSync::new(conn, store, &folder, &label, &path, identity.device_id());
    match sync.run(Duration::from_secs(seconds)) {
        Ok(report) => {
            println!(
                "结束：下载 {} 个文件，应答 {} 次块请求，发出 {} 次 IndexUpdate",
                report.downloaded, report.served, report.updates_sent
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("同步失败：{e}");
            ExitCode::from(1)
        }
    }
}