//! 把一个或多个文件夹挂成 Windows Cloud Files 同步根：对端的文件是占位符，
//! 读的时候（FETCH_DATA）才把块要回来。
//!
//! 两种运行方式：
//! - 单文件夹（原有 CLI）：`--addr --dir --folder --path ...`
//! - 配置文件（多文件夹）：`stc-mount --config <配置文件> [--tray] [--seconds N] [--background]`
//!   配置文件格式见 `stc_winfs::config` / README；每个文件夹使用独立身份/状态目录。
//!
//! `--seconds` 不给或给 0 就一直跑（Ctrl+C 结束）；断线或连不上对端时保持运行并按退避自动重连。
//! `--tray` 加系统托盘图标：右键可暂停/恢复同步、打开各文件夹、退出；tooltip 显示水合进度/重连状态。
//! `--install-autostart` / `--uninstall-autostart` 管理当前用户开机自启（安装需要 `--config`）。
//! `--background` 隐藏控制台窗口并把日志追加到文件（默认 `<配置文件>.log`，
//! 旧 CLI 为 `<状态目录>\stc-mount.log`；`--log-file` 可覆盖）。

use std::process::ExitCode;

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use stc_folder::engine::{FolderSync, SyncReport};
#[cfg(windows)]
use stc_folder::store::IndexStore;
#[cfg(windows)]
use stc_identity::DeviceIdentity;
#[cfg(windows)]
use stc_protocol::DeviceId;
#[cfg(windows)]
use stc_transport::{Connection, connect_with_timeout};
#[cfg(windows)]
use stc_winfs::config::load_config;
#[cfg(windows)]
use stc_winfs::instance::{
    InstanceGuard, config_guard_name, folder_guard_name, root_guard_name, state_guard_name,
};
#[cfg(windows)]
use stc_winfs::logging;
#[cfg(windows)]
use stc_winfs::paths;
#[cfg(windows)]
use stc_winfs::tray::{self, TrayFolderSpec};
#[cfg(windows)]
use stc_winfs::{CfHost, autostart, cfapi, winrt_reg};

#[cfg(windows)]
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
#[cfg(windows)]
const MAX_BACKOFF: Duration = Duration::from_secs(15);
#[cfg(windows)]
const STABLE_SESSION: Duration = Duration::from_secs(30);
#[cfg(windows)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(windows)]
#[derive(Default)]
struct Options {
    addr: Option<String>,
    dir: Option<PathBuf>,
    folder: Option<String>,
    path: Option<PathBuf>,
    label: Option<String>,
    expected: Option<DeviceId>,
    seconds: u64,
    cache_mb: f64,
    tray: bool,
    background: bool,
    config: Option<PathBuf>,
    log_file: Option<PathBuf>,
    install_autostart: bool,
    uninstall_autostart: bool,
}

#[cfg(windows)]
struct FolderSource {
    id: String,
    label: String,
    addr: String,
    path: PathBuf,
    state_dir: PathBuf,
    peer: Option<DeviceId>,
    cache_mb: f64,
}

#[cfg(windows)]
struct PreparedFolder {
    folder: String,
    label: String,
    addr: String,
    expected: Option<DeviceId>,
    identity: DeviceIdentity,
    root: PathBuf,
    index_path: PathBuf,
    cache_mb: f64,
    log_prefix: String,
}

#[cfg(windows)]
struct WorkerControls {
    pause: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<stc_folder::engine::HydrationProgress>>>,
    reconnect: Arc<AtomicBool>,
}

#[cfg(windows)]
struct WorkerSummary {
    label: String,
    report: SyncReport,
    hydrated_bytes: i64,
}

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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = Options::default();

    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        let value = args.get(i + 1).cloned();
        match (key, value) {
            ("--tray", _) => {
                opts.tray = true;
                i += 1;
            }
            ("--background", _) => {
                opts.background = true;
                i += 1;
            }
            ("--install-autostart", _) => {
                opts.install_autostart = true;
                i += 1;
            }
            ("--uninstall-autostart", _) => {
                opts.uninstall_autostart = true;
                i += 1;
            }
            ("--config", Some(v)) => {
                opts.config = Some(PathBuf::from(v));
                i += 2;
            }
            ("--log-file", Some(v)) => {
                opts.log_file = Some(PathBuf::from(v));
                i += 2;
            }
            ("--addr", Some(v)) => {
                opts.addr = Some(v);
                i += 2;
            }
            ("--dir", Some(v)) => {
                opts.dir = Some(PathBuf::from(v));
                i += 2;
            }
            ("--folder", Some(v)) => {
                opts.folder = Some(v);
                i += 2;
            }
            ("--path", Some(v)) => {
                opts.path = Some(PathBuf::from(v));
                i += 2;
            }
            ("--label", Some(v)) => {
                opts.label = Some(v);
                i += 2;
            }
            ("--expect", Some(v)) => {
                match v.parse::<DeviceId>() {
                    Ok(id) => opts.expected = Some(id),
                    Err(e) => {
                        eprintln!("DeviceId 不对：{e}");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            ("--seconds", Some(v)) => {
                match v.parse::<u64>() {
                    Ok(n) => opts.seconds = n,
                    Err(_) => {
                        eprintln!("--seconds 不是数字");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            ("--cache-mb", Some(v)) => {
                match v.parse::<f64>() {
                    Ok(n) if n >= 0.0 => opts.cache_mb = n,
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

    let has_legacy = opts.addr.is_some()
        || opts.dir.is_some()
        || opts.folder.is_some()
        || opts.path.is_some()
        || opts.label.is_some()
        || opts.expected.is_some()
        || opts.cache_mb > 0.0;

    if opts.install_autostart && opts.uninstall_autostart {
        eprintln!("--install-autostart 和 --uninstall-autostart 只能给一个");
        return ExitCode::from(2);
    }
    if opts.log_file.is_some() && !opts.background && !opts.install_autostart {
        eprintln!("--log-file 需要和 --background（或 --install-autostart）一起使用");
        return ExitCode::from(2);
    }
    if opts.install_autostart || opts.uninstall_autostart {
        if has_legacy {
            eprintln!("开机自启只支持配置文件方式（--config <文件>），不能和单文件夹参数混用");
            return ExitCode::from(2);
        }
        if opts.install_autostart {
            let Some(config_path) = opts.config.as_deref() else {
                eprintln!("--install-autostart 需要配合 --config <配置文件>");
                return ExitCode::from(2);
            };
            let config_abs = match std::path::absolute(config_path) {
                Ok(path) => path,
                Err(e) => {
                    eprintln!("配置路径不对：{e}");
                    return ExitCode::from(1);
                }
            };
            let config = match load_config(&config_abs) {
                Ok(config) => config,
                Err(e) => {
                    eprintln!("配置失败：{e}");
                    return ExitCode::from(1);
                }
            };
            if !(config.tray || opts.tray) {
                eprintln!("开机自启需要托盘：请在配置里设 tray = true，或加 --tray");
                return ExitCode::from(2);
            }
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(e) => {
                    eprintln!("取当前程序路径失败：{e}");
                    return ExitCode::from(1);
                }
            };
            let log_abs = match opts.log_file.as_deref() {
                Some(path) => match std::path::absolute(path) {
                    Ok(path) => Some(path),
                    Err(e) => {
                        eprintln!("日志路径不对：{e}");
                        return ExitCode::from(1);
                    }
                },
                None => None,
            };
            if let Some(log) = &log_abs {
                if let Err(e) = logging::check_writable(log) {
                    eprintln!("{e}");
                    return ExitCode::from(1);
                }
            }
            let mut command = format!(
                "\"{}\" --config \"{}\" --tray --background",
                exe.display(),
                config_abs.display()
            );
            if let Some(log) = &log_abs {
                command.push_str(&format!(" --log-file \"{}\"", log.display()));
            }
            if let Err(e) = autostart::install(&command) {
                eprintln!("安装开机自启失败：{e}");
                return ExitCode::from(1);
            }
            println!("已安装开机自启（当前用户）：{command}");
            let log_hint = log_abs.or_else(|| logging::default_log_path(Some(&config_abs), None));
            if let Some(log) = log_hint {
                println!("后台日志：{}", log.display());
            }
            return ExitCode::SUCCESS;
        } else {
            return match autostart::uninstall() {
                Ok(true) => {
                    println!("已移除开机自启（当前用户）");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!("当前用户没有 SyncTClientNext 开机自启项");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("移除开机自启失败：{e}");
                    ExitCode::from(1)
                }
            };
        }
    }

    // 后台模式：先接好日志文件再解析配置/获取守卫/挂载，这样启动阶段的失败也能落盘。
    let _background_log = if opts.background {
        let log = match setup_background_logging(&opts) {
            Ok(log) => log,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
        println!(
            "===== SyncTClient Next {} 启动 pid={} 日志={} =====",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            log.path().display()
        );
        let console = autostart::hide_console_window();
        println!("[后台] {console}");
        Some(log)
    } else {
        None
    };

    let (sources, tray_enabled, config_abs) = if let Some(config_path) = &opts.config {
        if has_legacy {
            eprintln!(
                "使用 --config 时不能再给 --addr/--dir/--folder/--path/--label/--expect/--cache-mb"
            );
            return ExitCode::from(2);
        }
        let config_abs = match std::path::absolute(config_path) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("配置路径不对：{e}");
                return ExitCode::from(1);
            }
        };
        let config = match load_config(&config_abs) {
            Ok(config) => config,
            Err(e) => {
                eprintln!("配置失败：{e}");
                return ExitCode::from(1);
            }
        };
        let tray_enabled = config.tray || opts.tray;
        let sources = config
            .folders
            .into_iter()
            .map(|folder| FolderSource {
                id: folder.id,
                label: folder.label,
                addr: folder.addr,
                path: folder.path,
                state_dir: folder.state_dir,
                peer: folder.peer,
                cache_mb: folder.cache_mb,
            })
            .collect();
        (sources, tray_enabled, Some(config_abs))
    } else {
        let (Some(addr), Some(dir), Some(folder), Some(path)) =
            (opts.addr.clone(), opts.dir.clone(), opts.folder.clone(), opts.path.clone())
        else {
            eprintln!(
                "用法：stc-mount --config <配置文件> [--tray] [--seconds <N>] [--background] [--log-file <文件>]\n       stc-mount --addr <地址> --dir <身份/状态目录> --folder <文件夹ID> --path <本地目录> [--label <标签>] [--expect <DeviceId>] [--seconds <N>] [--cache-mb <N>] [--tray] [--background] [--log-file <文件>]\n       stc-mount --config <配置文件> --install-autostart [--log-file <文件>] | --uninstall-autostart\n       后台日志默认 <配置文件>.log（旧 CLI 为 <状态目录>\\stc-mount.log）；--log-file 需与 --background 或 --install-autostart 一起用"
            );
            return ExitCode::from(2);
        };
        let label = opts.label.clone().unwrap_or_else(|| folder.clone());
        (
            vec![FolderSource {
                id: folder,
                label,
                addr,
                path,
                state_dir: dir,
                peer: opts.expected,
                cache_mb: opts.cache_mb,
            }],
            opts.tray,
            None,
        )
    };

    // 单实例：同一配置、folder ID、同步根目录和状态目录都只能被一个进程使用。
    let mut guards: Vec<InstanceGuard> = Vec::new();
    if let Some(path) = &config_abs {
        if let Err(code) = acquire_guard(&mut guards, &config_guard_name(path)) {
            return code;
        }
    }
    for source in &sources {
        for name in [
            folder_guard_name(&source.id),
            root_guard_name(&source.path),
            state_guard_name(&source.state_dir),
        ] {
            if let Err(code) = acquire_guard(&mut guards, &name) {
                return code;
            }
        }
    }

    // 预加载每个文件夹的身份，并先把目录/索引库校验一遍；失败时还没挂任何东西，直接退出。
    let multi = sources.len() > 1;
    let mut prepared: Vec<PreparedFolder> = Vec::with_capacity(sources.len());
    let mut roots: HashSet<String> = HashSet::new();
    let mut states: HashSet<String> = HashSet::new();
    for source in sources {
        let prefix = if multi {
            format!("[{}] ", source.label)
        } else {
            String::new()
        };
        let state_dir = match std::path::absolute(&source.state_dir) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("{prefix}状态目录路径不对：{e}");
                return ExitCode::from(1);
            }
        };
        let root = match std::path::absolute(&source.path) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("{prefix}同步根路径不对：{e}");
                return ExitCode::from(1);
            }
        };
        if paths::overlap(&root, &state_dir) {
            eprintln!(
                "{prefix}同步根与状态目录不能相同或互相包含：{} / {}",
                root.display(),
                state_dir.display()
            );
            return ExitCode::from(1);
        }
        if !roots.insert(paths::comparison_key(&root)) {
            eprintln!("{prefix}同步根路径重复：{}", root.display());
            return ExitCode::from(1);
        }
        if !states.insert(paths::comparison_key(&state_dir)) {
            eprintln!(
                "{prefix}状态目录重复：{}（每个文件夹必须有独立身份/状态目录）",
                state_dir.display()
            );
            return ExitCode::from(1);
        }
        if let Err(e) = std::fs::create_dir_all(&state_dir) {
            eprintln!("{prefix}状态目录创建失败：{e}");
            return ExitCode::from(1);
        }
        let identity = match DeviceIdentity::load_or_generate(&state_dir) {
            Ok(identity) => identity,
            Err(e) => {
                eprintln!("{prefix}身份失败：{e}");
                return ExitCode::from(1);
            }
        };
        let index_path = state_dir.join(format!("index-{}.db", source.id));
        if let Err(e) = IndexStore::open(&index_path) {
            eprintln!("{prefix}索引库失败：{e}");
            return ExitCode::from(1);
        }
        if let Err(e) = std::fs::create_dir_all(&root) {
            eprintln!("{prefix}建目录失败：{e}");
            return ExitCode::from(1);
        }
        prepared.push(PreparedFolder {
            folder: source.id,
            label: source.label,
            addr: source.addr,
            expected: source.peer,
            identity,
            root,
            index_path,
            cache_mb: source.cache_mb,
            log_prefix: prefix,
        });
    }

    for folder in &prepared {
        println!(
            "{}本机 DeviceId: {}",
            folder.log_prefix,
            folder.identity.device_id()
        );
        if folder.cache_mb > 0.0 {
            println!("{}缓存上限：{} MB", folder.log_prefix, folder.cache_mb);
        }
    }

    let tray = if tray_enabled {
        let specs: Vec<TrayFolderSpec> = prepared
            .iter()
            .map(|folder| TrayFolderSpec {
                label: folder.label.clone(),
                root: folder.root.clone(),
            })
            .collect();
        match tray::start_multi(&specs) {
            Ok(tray) => Some(tray),
            Err(e) => {
                eprintln!("托盘启动失败：{e}");
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    let pause = tray
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), |tray| tray.pause_flag());
    let quit = tray
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), |tray| tray.quit_flag());
    let folder_count = prepared.len();
    let mut controls: Vec<WorkerControls> = Vec::with_capacity(folder_count);
    for index in 0..folder_count {
        let progress = tray
            .as_ref()
            .and_then(|tray| tray.folder_progress(index))
            .unwrap_or_else(|| Arc::new(Mutex::new(None)));
        let reconnect = tray
            .as_ref()
            .and_then(|tray| tray.folder_reconnect(index))
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        controls.push(WorkerControls {
            pause: Arc::clone(&pause),
            quit: Arc::clone(&quit),
            progress,
            reconnect,
        });
    }

    let deadline = if opts.seconds == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(opts.seconds))
    };
    let setup_lock = Arc::new(Mutex::new(()));
    let mut handles: Vec<(String, std::thread::JoinHandle<Result<WorkerSummary, String>>)> =
        Vec::new();
    let mut spawn_failed: Vec<String> = Vec::new();

    for (folder, control) in prepared.into_iter().zip(controls) {
        let label = folder.label.clone();
        let setup_lock = Arc::clone(&setup_lock);
        let panic_quit = Arc::clone(&quit);
        match std::thread::Builder::new()
            .name(format!("stc-folder-{}", folder.folder))
            .spawn(move || {
                catch_worker_panic(
                    || run_folder_worker(folder, control, deadline, setup_lock),
                    &panic_quit,
                )
                .and_then(|result| result)
            })
        {
            Ok(handle) => handles.push((label, handle)),
            Err(e) => {
                eprintln!("文件夹 [{label}] 启动工作线程失败：{e}");
                spawn_failed.push(label);
                quit.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    let mut outcomes: Vec<(String, Result<WorkerSummary, String>)> = Vec::new();
    for (label, handle) in handles {
        match handle.join() {
            Ok(result) => outcomes.push((label, result)),
            Err(_) => outcomes.push((label, Err("工作线程异常退出".to_owned()))),
        }
    }
    if let Some(tray) = tray {
        tray.close();
    }

    let mut summaries: Vec<WorkerSummary> = Vec::new();
    let mut failed = !spawn_failed.is_empty();
    for (label, result) in outcomes {
        match result {
            Ok(summary) => summaries.push(summary),
            Err(e) => {
                eprintln!("文件夹 [{label}] 失败：{e}");
                failed = true;
            }
        }
    }

    if folder_count == 1 && summaries.len() == 1 && !failed {
        println!(
            "本次运行结束：{}",
            summary_body(&summaries[0].report, summaries[0].hydrated_bytes)
        );
    } else if !summaries.is_empty() {
        for summary in &summaries {
            println!(
                "文件夹 [{}]：{}",
                summary.label,
                summary_body(&summary.report, summary.hydrated_bytes)
            );
        }
        let aggregate = aggregate_summaries(&summaries);
        println!(
            "本次运行结束：{} 个文件夹，{}",
            summaries.len(),
            summary_body(&aggregate.0, aggregate.1)
        );
    } else if !failed {
        println!("本次运行结束：没有文件夹");
    }

    drop(guards);
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(windows)]
fn acquire_guard(guards: &mut Vec<InstanceGuard>, name: &str) -> Result<(), ExitCode> {
    match InstanceGuard::acquire(name) {
        Ok(guard) => {
            guards.push(guard);
            Ok(())
        }
        Err(e) => {
            eprintln!("{e}");
            Err(ExitCode::from(1))
        }
    }
}

#[cfg(windows)]
fn setup_background_logging(opts: &Options) -> Result<logging::BackgroundLog, String> {
    if let Some(path) = &opts.log_file {
        return logging::redirect_to_file(path);
    }
    let Some(default) = logging::default_log_path(opts.config.as_deref(), opts.dir.as_deref()) else {
        return Err(
            "--background 需要 --config、--dir 或 --log-file 才能确定日志文件".to_owned(),
        );
    };
    match logging::redirect_to_file(&default) {
        Ok(log) => Ok(log),
        Err(first_error) => {
            let fallback = std::env::temp_dir().join("SyncTClientNext.log");
            match logging::redirect_to_file(&fallback) {
                Ok(log) => {
                    println!(
                        "[日志] 默认日志 {} 打不开（{first_error}），改用 {}",
                        default.display(),
                        fallback.display()
                    );
                    Ok(log)
                }
                Err(second_error) => Err(format!(
                    "后台日志打不开：{first_error}；备用 {} 也失败：{second_error}",
                    fallback.display()
                )),
            }
        }
    }
}

/// 在线程闭包外捕获 worker panic：记录错误并置全局 quit，让其它 worker 收尾。
#[cfg(windows)]
fn catch_worker_panic<T>(f: impl FnOnce() -> T, quit: &AtomicBool) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(_) => {
            quit.store(true, Ordering::Relaxed);
            Err("工作线程 panic".to_owned())
        }
    }
}

#[cfg(windows)]
fn summary_body(report: &SyncReport, hydrated_bytes: i64) -> String {
    format!(
        "占位符 {} 个，水合 {} 次，驱逐 {} 个（缓存剩 {} B），下载 {} 个文件，应答 {} 次块请求，发出 {} 次 IndexUpdate",
        report.placeholders,
        report.hydrations,
        report.evicted,
        hydrated_bytes,
        report.downloaded,
        report.served,
        report.updates_sent
    )
}

#[cfg(windows)]
fn aggregate_summaries(summaries: &[WorkerSummary]) -> (SyncReport, i64) {
    let mut total = SyncReport::default();
    let mut hydrated = 0i64;
    for summary in summaries {
        total.placeholders += summary.report.placeholders;
        total.hydrations += summary.report.hydrations;
        total.evicted += summary.report.evicted;
        total.downloaded += summary.report.downloaded;
        total.served += summary.report.served;
        total.updates_sent += summary.report.updates_sent;
        hydrated += summary.hydrated_bytes;
    }
    (total, hydrated)
}

#[cfg(windows)]
fn run_folder_worker(
    target: PreparedFolder,
    controls: WorkerControls,
    deadline: Option<Instant>,
    setup_lock: Arc<Mutex<()>>,
) -> Result<WorkerSummary, String> {
    // 仅调试构建可用的故障注入钩子，用于真机验证多 worker 失败收尾。
    #[cfg(debug_assertions)]
    if std::env::var("STC_TEST_PANIC_WORKER").ok().as_deref() == Some(target.folder.as_str()) {
        // 留一点时间让兄弟 worker 先挂上，验证已挂载的同步根也能被收尾。
        std::thread::sleep(Duration::from_millis(800));
        panic!("测试注入：文件夹 {} 的 worker panic", target.folder);
    }
    #[cfg(debug_assertions)]
    if std::env::var("STC_TEST_FAIL_WORKER").ok().as_deref() == Some(target.folder.as_str()) {
        std::thread::sleep(Duration::from_millis(800));
        controls.quit.store(true, Ordering::Relaxed);
        return Err(format!("测试注入：文件夹 {} 初始化失败", target.folder));
    }

    let prefix = target.log_prefix.clone();

    // 同步根注册/连接串行化，避免多个文件夹同时向 CFAPI/WinRT 注册时抢跑。
    let mount = {
        let _guard = setup_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sid = winrt_reg::current_user_sid();
        let sync_root_id = format!("SyncTClientNext!{sid}!{}", target.folder);
        let display_name = format!("SyncTClient Next - {}", target.label);
        let winrt = winrt_reg::register(
            &target.root,
            &sync_root_id,
            &display_name,
            winrt_reg::DEFAULT_ICON,
            env!("CARGO_PKG_VERSION"),
        );
        match &winrt {
            Ok(()) => println!("{prefix}Shell 注册（WinRT）完成：{sync_root_id}"),
            Err(e) => {
                println!(
                    "{prefix}WinRT 注册失败（{e}），退回 CfRegisterSyncRoot（无 Explorer 集成）"
                );
                if let Err(e2) = cfapi::register_sync_root(
                    &target.root,
                    env!("CARGO_PKG_VERSION"),
                    target.identity.device_id().as_bytes(),
                ) {
                    controls.quit.store(true, Ordering::Relaxed);
                    return Err(format!("注册同步根失败：{e2}"));
                }
            }
        }
        #[cfg(debug_assertions)]
        if std::env::var("STC_TEST_FAIL_CONNECT_WORKER").ok().as_deref()
            == Some(target.folder.as_str())
        {
            eprintln!("{prefix}连接同步根失败：测试注入");
            controls.quit.store(true, Ordering::Relaxed);
            return Err("连接同步根失败：测试注入".to_owned());
        }
        match cfapi::connect_sync_root(&target.root) {
            Ok(mount) => mount,
            Err(e) => {
                eprintln!("{prefix}连接同步根失败：{e}");
                // 不调用 CfUnregisterSyncRoot：它会删除同步根里的占位符。保留注册，
                // 后续启动会刷新；失败时只置全局 quit，让其它 worker 断开并收尾。
                controls.quit.store(true, Ordering::Relaxed);
                return Err(format!("连接同步根失败：{e}"));
            }
        }
    };
    println!("{prefix}同步根已挂上：{}", target.root.display());

    let mut host = CfHost::new(
        target.root.clone(),
        mount.key,
        mount.state.clone(),
        mount.events,
    );

    let mut totals = SyncReport::default();
    let mut last_hydrated_bytes: i64 = 0;
    let mut connected_once = false;
    let mut backoff = INITIAL_BACKOFF;
    let mut reconnect_attempt: u32 = 0;

    loop {
        if should_stop(&controls.quit, deadline) {
            break;
        }

        let tag = if connected_once { "[重连]" } else { "[连接]" };
        let attempt_timeout = remaining_time(deadline)
            .map_or(CONNECT_TIMEOUT, |remaining| remaining.min(CONNECT_TIMEOUT));
        let session = (|| -> Result<(Connection, IndexStore), String> {
            let store = IndexStore::open(&target.index_path)
                .map_err(|e| format!("打开索引库失败：{e}"))?;
            let conn =
                connect_with_timeout(&target.addr, &target.identity, target.expected, attempt_timeout)
                    .map_err(|e| format!("连接 {} 失败：{e}", target.addr))?;
            Ok((conn, store))
        })();
        let (conn, store) = match session {
            Ok(session) => session,
            Err(reason) => {
                controls.reconnect.store(true, Ordering::Relaxed);
                reconnect_attempt = reconnect_attempt.saturating_add(1);
                let delay = backoff;
                println!(
                    "{prefix}{tag} {reason}；{} 秒后重试（第 {reconnect_attempt} 次）",
                    delay.as_secs()
                );
                if wait_before_reconnect(delay, &controls.quit, deadline) {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        controls.reconnect.store(false, Ordering::Relaxed);
        if connected_once {
            println!(
                "{prefix}[重连] 已重新连接对端：{}",
                conn.device_id()
            );
        } else {
            println!("{prefix}对端 DeviceId: {}", conn.device_id());
            connected_once = true;
        }
        let connected_at = Instant::now();

        let mut sync = FolderSync::new(
            conn,
            store,
            &target.folder,
            &target.label,
            &target.root,
            target.identity.device_id(),
        );
        sync.enable_placeholder_mode();
        if target.cache_mb > 0.0 {
            sync.set_cache_limit((target.cache_mb * 1024.0 * 1024.0) as i64);
        }
        sync.set_control_flags(Arc::clone(&controls.pause), Arc::clone(&controls.quit));
        sync.set_progress_slot(Arc::clone(&controls.progress));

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
            Err(e) => eprintln!("{prefix}[重连] 同步会话失败：{e}"),
        }
        drop(sync);
        *controls
            .progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if should_stop(&controls.quit, deadline) {
            break;
        }

        controls.reconnect.store(true, Ordering::Relaxed);
        if connected_at.elapsed() >= STABLE_SESSION {
            backoff = INITIAL_BACKOFF;
            reconnect_attempt = 0;
        }
        reconnect_attempt = reconnect_attempt.saturating_add(1);
        let delay = backoff;
        println!(
            "{prefix}[重连] 连接已断开；{} 秒后重连（第 {reconnect_attempt} 次）",
            delay.as_secs()
        );
        if wait_before_reconnect(delay, &controls.quit, deadline) {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    cfapi::disconnect_sync_root(mount.key);
    println!("{prefix}同步根已断开（注册保留）");
    Ok(WorkerSummary {
        label: target.label,
        report: totals,
        hydrated_bytes: last_hydrated_bytes,
    })
}

#[cfg(windows)]
fn should_stop(quit: &AtomicBool, deadline: Option<Instant>) -> bool {
    quit.load(Ordering::Relaxed)
        || deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

#[cfg(windows)]
fn remaining_time(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

/// 等退避时间；期间每 100ms 检查一次退出/到达时限。返回 true 表示应该直接退出。
#[cfg(windows)]
fn wait_before_reconnect(delay: Duration, quit: &AtomicBool, deadline: Option<Instant>) -> bool {
    let end = Instant::now() + delay;
    loop {
        if should_stop(quit, deadline) {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return false;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(100)));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn worker_panic_sets_quit_flag() {
        let quit = AtomicBool::new(false);
        let result =
            catch_worker_panic(|| -> Result<(), String> { panic!("测试 panic") }, &quit);
        assert!(result.is_err());
        assert!(quit.load(Ordering::Relaxed));
    }
}
