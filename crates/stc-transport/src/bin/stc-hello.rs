//! 手动探测：连上一个 BEP 端点，走完 TLS → Hello → ClusterConfig，把看到的东西打出来。
//!
//! 用法：stc-hello <地址> [--dir <身份目录>] [--expect <DeviceId>]

use std::path::PathBuf;
use std::process::ExitCode;

use stc_identity::DeviceIdentity;
use stc_protocol::DeviceId;
use stc_transport::connect;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法：stc-hello <地址> [--dir <身份目录>] [--expect <DeviceId>]");
        return ExitCode::from(2);
    }

    let mut addr: Option<String> = None;
    let mut dir = std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join("SyncTClientNext").join("probe-identity"))
        .unwrap_or_else(|| PathBuf::from("stc-hello-identity"));
    let mut expected: Option<DeviceId> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" if i + 1 < args.len() => {
                dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--expect" if i + 1 < args.len() => {
                match args[i + 1].parse::<DeviceId>() {
                    Ok(id) => expected = Some(id),
                    Err(e) => {
                        eprintln!("DeviceId 不对：{e}");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            other => {
                addr = Some(other.to_owned());
                i += 1;
            }
        }
    }

    let Some(addr) = addr else {
        eprintln!("没给地址");
        return ExitCode::from(2);
    };

    let identity = match DeviceIdentity::load_or_generate(&dir) {
        Ok(identity) => identity,
        Err(e) => {
            eprintln!("身份失败：{e}");
            return ExitCode::from(1);
        }
    };

    println!("本机 DeviceId: {}", identity.device_id());
    println!("身份目录: {}", dir.display());

    match connect(&addr, &identity, expected) {
        Ok(session) => {
            let peer = session.peer();
            println!("连上了: {}", addr);
            println!("对端 DeviceId: {}", peer.device_id);
            println!(
                "ALPN: {}",
                peer.alpn
                    .as_deref()
                    .map_or_else(|| "（无）".to_owned(), |p| String::from_utf8_lossy(p).into_owned())
            );
            println!("对端 Hello:");
            println!("  device_name:    {}", peer.hello.device_name);
            println!("  client_name:    {}", peer.hello.client_name);
            println!("  client_version: {}", peer.hello.client_version);
            println!("  num_connections: {}", peer.hello.num_connections);
            println!("对端 ClusterConfig: {} 个文件夹", peer.cluster_config.folders.len());
            for folder in &peer.cluster_config.folders {
                println!(
                    "  - {} (label {:?}, type {}, stop {}), {} 台设备",
                    folder.id,
                    folder.label,
                    folder.r#type,
                    folder.stop_reason,
                    folder.devices.len()
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("失败：{e}");
            ExitCode::from(1)
        }
    }
}