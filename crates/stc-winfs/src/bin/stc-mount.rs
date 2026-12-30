//! 把一个文件夹挂成 Windows Cloud Files 同步根：对端的文件是占位符，
//! 读的时候（FETCH_DATA）才把块要回来。
//!
//! 用法：
//!   stc-mount --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录>
//!            [--label <标签>] [--expect <DeviceId>] [--seconds <N>] [--cache-mb <N>] [--tray]
//!
//! `--seconds` 不给或给 0 就一直跑（Ctrl+C 结束）；断线或连不上对端时保持运行并按退避自动重连。
//! `--tray` 加系统托盘图标：右键可暂停/恢复同步、打开同步文件夹、退出；tooltip 显示水合进度/重连状态。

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
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use stc_folder::engine::{FolderSync, SyncReport};
    use stc_folder::store::IndexStore;
    use stc_identity::DeviceIdentity;
    use stc_protocol::DeviceId;
    use stc_transport::{Connection, connect_with_timeout};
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
    let mut cache_mb: f64 = 0.0;
    let mut tray_enabled = false;

    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        let value = args.get(i + 1).cloned();
        match (key, value) {
            ("--tray", _) => {
                tray_enabled = true;
                i += 1;
            }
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
            ("--cache-mb", Some(v)) => {
                match v.parse::<f64>() {
                    Ok(n) if n >= 0.0 => cache_mb = n,
                    _ => {
                        eprintln!("--cache-mb 不是数字");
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
            "用法：stc-mount --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录> [--label <标签>] [--expect <DeviceId>] [--seconds <N>] [--cache-mb <N>] [--tray]"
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

    let index_path = dir.join(format!("index-{folder}.db"));
    if let Err(e) = IndexStore::open(&index_path) {
        eprintln!("索引库失败：{e}");
        return ExitCode::from(1);
    }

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

    // 先让 Shell 认识这个同步根（WinRT）：导航栏节点、云状态图标、标准右键
    // （下载 / 释放空间 / 始终保留）。失败就退回 CfRegisterSyncRoot ——
    // 那样占位符和水合照样能用，只是 Explorer 不知道。
    let sid = stc_winfs::winrt_reg::current_user_sid();
    let sync_root_id = format!("SyncTClientNext!{sid}!{folder}");
    let display_name = format!("SyncTClient Next - {label}");
    let winrt = stc_winfs::winrt_reg::register(
        &root,
        &sync_root_id,
        &display_name,
        stc_winfs::winrt_reg::DEFAULT_ICON,
        env!("CARGO_PKG_VERSION"),
    );
    match &winrt {
        Ok(()) => println!("Shell 注册（WinRT）完成：{sync_root_id}"),
        Err(e) => {
            println!("WinRT 注册失败（{e}），退回 CfRegisterSyncRoot（无 Explorer 集成）");
            if let Err(e2) = cfapi::register_sync_root(
                &root,
                env!("CARGO_PKG_VERSION"),
                identity.device_id().as_bytes(),
            ) {
                eprintln!("注册同步根失败：{e2}");
                return ExitCode::from(1);
            }
        }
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
    if cache_mb > 0.0 {
        println!("缓存上限：{cache_mb} MB");
    }

    let tray = if tray_enabled {
        match stc_winfs::tray::start(&root, &label) {
            Ok(tray) => Some(tray),
            Err(e) => {
                eprintln!("托盘启动失败：{e}");
                cfapi::disconnect_sync_root(mount.key);
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };
    let pause_flag = tray.as_ref().map(|tray| tray.pause_flag());
    let quit_flag = tray.as_ref().map(|tray| tray.quit_flag());
    let progress_slot = tray.as_ref().map(|tray| tray.progress_slot());
    let reconnect_flag = tray.as_ref().map(|tray| tray.reconnect_flag());

    const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(15);
    const STABLE_SESSION: Duration = Duration::from_secs(30);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

    // `--seconds` 现在是整个运行阶段的时限：连接、退避和所有重连都算在内。
    let deadline = if seconds == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(seconds))
    };
    let mut totals = SyncReport::default();
    let mut last_hydrated_bytes: i64 = 0;
    let mut connected_once = false;
    let mut backoff = INITIAL_BACKOFF;
    let mut reconnect_attempt: u32 = 0;

    loop {
        if should_stop(quit_flag.as_deref(), deadline) {
            break;
        }

        // 索引库校验和 TCP/TLS/Hello 握手都算一次连接尝试。失败不退出，按退避重试。
        let tag = if connected_once { "[重连]" } else { "[连接]" };
        let attempt_timeout = remaining_time(deadline)
            .map_or(CONNECT_TIMEOUT, |remaining| remaining.min(CONNECT_TIMEOUT));
        let session = (|| -> Result<(Connection, IndexStore), String> {
            let store =
                IndexStore::open(&index_path).map_err(|e| format!("打开索引库失败：{e}"))?;
            let conn = connect_with_timeout(&addr, &identity, expected, attempt_timeout)
                .map_err(|e| format!("连接 {addr} 失败：{e}"))?;
            Ok((conn, store))
        })();
        let (conn, store) = match session {
            Ok(session) => session,
            Err(reason) => {
                if let Some(flag) = &reconnect_flag {
                    flag.store(true, Ordering::Relaxed);
                }
                reconnect_attempt = reconnect_attempt.saturating_add(1);
                let delay = backoff;
                println!(
                    "{tag} {reason}；{} 秒后重试（第 {reconnect_attempt} 次）",
                    delay.as_secs()
                );
                if wait_before_reconnect(delay, quit_flag.as_deref(), deadline) {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        if let Some(flag) = &reconnect_flag {
            flag.store(false, Ordering::Relaxed);
        }
        if connected_once {
            println!("[重连] 已重新连接对端：{}", conn.device_id());
        } else {
            println!("本机 DeviceId: {}", identity.device_id());
            println!("对端 DeviceId: {}", conn.device_id());
            connected_once = true;
        }
        let connected_at = Instant::now();

        let mut sync = FolderSync::new(conn, store, &folder, &label, &root, identity.device_id());
        sync.enable_placeholder_mode();
        if cache_mb > 0.0 {
            sync.set_cache_limit((cache_mb * 1024.0 * 1024.0) as i64);
        }
        if let (Some(pause), Some(quit)) = (&pause_flag, &quit_flag) {
            sync.set_control_flags(Arc::clone(pause), Arc::clone(quit));
        }
        if let Some(slot) = &progress_slot {
            sync.set_progress_slot(Arc::clone(slot));
        }

        let remaining = remaining_time(deadline);
        if remaining == Some(Duration::ZERO) {
            break;
        }
        let result = sync.run_mount(&mut host, Duration::from_millis(200), remaining);
        match &result {
            Ok(report) => {
                last_hydrated_bytes = sync.hydrated_bytes();
                totals.placeholders += report.placeholders;
                totals.hydrations += report.hydrations;
                totals.evicted += report.evicted;
                totals.downloaded += report.downloaded;
                totals.served += report.served;
                totals.updates_sent += report.updates_sent;
            }
            Err(e) => eprintln!("[重连] 同步会话失败：{e}"),
        }
        drop(sync);
        if let Some(slot) = &progress_slot {
            *slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        if should_stop(quit_flag.as_deref(), deadline) {
            break;
        }

        if let Some(flag) = &reconnect_flag {
            flag.store(true, Ordering::Relaxed);
        }
        if connected_at.elapsed() >= STABLE_SESSION {
            backoff = INITIAL_BACKOFF;
            reconnect_attempt = 0;
        }
        reconnect_attempt = reconnect_attempt.saturating_add(1);
        let delay = backoff;
        println!(
            "[重连] 连接已断开；{} 秒后重连（第 {reconnect_attempt} 次）",
            delay.as_secs()
        );
        if wait_before_reconnect(delay, quit_flag.as_deref(), deadline) {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    if let Some(tray) = tray {
        tray.close();
    }

    // 收尾：只断开连接，**不撤销注册**——
    // CfUnregisterSyncRoot 会把根里的占位符文件一起删掉（实测）。同步根跟
    // OneDrive 一样应该活过进程重启：下次启动再连上就行。
    cfapi::disconnect_sync_root(mount.key);
    println!("同步根已断开（注册保留）");

    println!(
        "本次运行结束：占位符 {} 个，水合 {} 次，驱逐 {} 个（缓存剩 {} B），下载 {} 个文件，应答 {} 次块请求，发出 {} 次 IndexUpdate",
        totals.placeholders,
        totals.hydrations,
        totals.evicted,
        last_hydrated_bytes,
        totals.downloaded,
        totals.served,
        totals.updates_sent
    );
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn should_stop(
    quit: Option<&std::sync::atomic::AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> bool {
    quit.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
}

#[cfg(windows)]
fn remaining_time(deadline: Option<std::time::Instant>) -> Option<std::time::Duration> {
    deadline.map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()))
}

/// 等退避时间；期间每 100ms 检查一次退出/到达时限。返回 true 表示应该直接退出。
#[cfg(windows)]
fn wait_before_reconnect(
    delay: std::time::Duration,
    quit: Option<&std::sync::atomic::AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> bool {
    let end = std::time::Instant::now() + delay;
    loop {
        if should_stop(quit, deadline) {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return false;
        }
        std::thread::sleep((end - now).min(std::time::Duration::from_millis(100)));
    }
}
