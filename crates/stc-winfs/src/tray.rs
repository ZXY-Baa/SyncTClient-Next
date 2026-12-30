//! 系统托盘图标：暂停/恢复同步、显示当前水合进度、打开同步文件夹、退出。
//!
//! 只依赖 Win32 的用户态 API（不引额外 crate）。托盘线程跑一个隐藏窗口的消息循环，
//! 通过共享的原子标志/进度槽和引擎通信：
//!
//! - 暂停：引擎停止后台同步（扫描、占位符、纳管、固定水合、驱逐、对端索引处理），
//!   但**用户读占位符触发的按需水合仍会继续**；
//! - 进度：引擎在每次 `FETCH_DATA` 期间把 `HydrationProgress` 写进共享槽，
//!   托盘定时读出来刷新 tooltip（暂停时显示「已暂停同步」）；
//! - Explorer 重启：隐藏窗口收到系统广播的 `TaskbarCreated` 后重新添加图标，
//!   当前暂停状态 / 水合进度保持；
//! - 退出：设置退出标志并移除图标，`stc-mount` 的主循环随后收尾断开。

use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use stc_folder::engine::HydrationProgress;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HMENU, IDI_APPLICATION, LoadIconW,
    MENU_ITEM_FLAGS, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowTextW,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::PCWSTR;

/// 隐藏窗口的类名（也方便真机测试用 `FindWindowW` 找到托盘窗口）。
const TRAY_WINDOW_CLASS: &str = "SyncTClientNextTray";
const TRAY_ICON_ID: u32 = 1;
const TRAY_TIMER_ID: usize = 1;
const TRAY_TIMER_MS: u32 = 500;
/// 托盘回调消息：`WM_APP + 1` 是自定义消息的安全起点。
const WM_TRAY_ICON: u32 = WM_APP + 1;

const CMD_OPEN_FOLDER: usize = 1001;
const CMD_TOGGLE_PAUSE: usize = 1002;
const CMD_QUIT: usize = 1003;
/// 多文件夹菜单里「打开 <文件夹>」的起始命令 ID；`1001` 仍兼容单文件夹打开第一个。
const CMD_OPEN_BASE: usize = 2000;

/// 当前唯一托盘共享状态。WndProc 只能拿到 HWND，通过这个全局表找到状态。
///
/// 同一进程只支持一个托盘（`start` 会拒绝重复启动）。
static ACTIVE: Mutex<Option<Arc<TrayShared>>> = Mutex::new(None);

/// 托盘要展示的一个文件夹。
#[derive(Debug, Clone)]
pub struct TrayFolderSpec {
    pub label: String,
    pub root: PathBuf,
}

struct TrayFolder {
    label: String,
    root: PathBuf,
    /// 连接断开、正在重连（由 `stc-mount` 设置）；暂停状态优先显示。
    reconnecting: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<HydrationProgress>>>,
}

struct TrayShared {
    pause: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    folders: Vec<TrayFolder>,
    /// 上一次写进 tooltip 的文字；没变化就不重复调 Shell_NotifyIconW。
    last_status: Mutex<String>,
    /// `RegisterWindowMessageW("TaskbarCreated")` 得到的消息号；Explorer 重启时系统广播它。
    taskbar_created: u32,
}

struct TrayFolderState {
    reconnecting: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<HydrationProgress>>>,
}

/// 托盘句柄：把全局暂停/退出标志和每个文件夹的进度/重连槽交给引擎，退出时停掉托盘线程。
pub struct TrayHandle {
    pause: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    folders: Vec<TrayFolderState>,
    /// HWND 是窗口线程的指针；转成 isize 存在这里，避免给 TrayHandle 加平台约束。
    hwnd: isize,
    join: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// 引擎用的暂停标志（true = 已暂停后台同步）。
    #[must_use]
    pub fn pause_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.pause)
    }

    /// 引擎用的退出标志（true = 尽快退出）。
    #[must_use]
    pub fn quit_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.quit)
    }

    #[must_use]
    pub fn folder_count(&self) -> usize {
        self.folders.len()
    }

    /// 第 `index` 个文件夹的水合进度共享槽。
    #[must_use]
    pub fn folder_progress(&self, index: usize) -> Option<Arc<Mutex<Option<HydrationProgress>>>> {
        self.folders
            .get(index)
            .map(|folder| Arc::clone(&folder.progress))
    }

    /// 第 `index` 个文件夹的重连标志。
    #[must_use]
    pub fn folder_reconnect(&self, index: usize) -> Option<Arc<AtomicBool>> {
        self.folders
            .get(index)
            .map(|folder| Arc::clone(&folder.reconnecting))
    }

    /// 单文件夹兼容：第一个文件夹的水合进度共享槽。
    #[must_use]
    pub fn progress_slot(&self) -> Arc<Mutex<Option<HydrationProgress>>> {
        self.folder_progress(0)
            .unwrap_or_else(|| Arc::new(Mutex::new(None)))
    }

    /// 单文件夹兼容：第一个文件夹的重连标志。
    #[must_use]
    pub fn reconnect_flag(&self) -> Arc<AtomicBool> {
        self.folder_reconnect(0).unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
    }

    /// 移除托盘图标并等待托盘线程结束。可以重复调用（`Drop` 也会兜底）。
    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(join) = self.join.take() {
            if !join.is_finished() {
                // 窗口已经销毁时 PostMessageW 会失败，忽略即可；下面 join 依然会返回。
                let hwnd = HWND(self.hwnd as *mut c_void);
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            let _ = join.join();
        }
        clear_active();
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动单文件夹托盘（兼容入口）。`root` 是「打开同步文件夹」要打开的本机目录。
pub fn start(root: &Path, label: &str) -> Result<TrayHandle, String> {
    start_multi(&[TrayFolderSpec {
        label: label.to_owned(),
        root: root.to_path_buf(),
    }])
}

/// 启动一个托盘管理多个文件夹（至少一个）。每个文件夹有独立的进度/重连槽，
/// 暂停/退出是全局的。返回前已经创建好图标并进入消息循环。
pub fn start_multi(folders: &[TrayFolderSpec]) -> Result<TrayHandle, String> {
    if folders.is_empty() {
        return Err("托盘至少需要一个文件夹".to_owned());
    }
    let pause = Arc::new(AtomicBool::new(false));
    let quit = Arc::new(AtomicBool::new(false));
    let taskbar_created = register_taskbar_created_message();
    if taskbar_created == 0 {
        eprintln!("[托盘] 警告：注册 TaskbarCreated 消息失败，Explorer 重启后图标不会自动恢复");
    }
    let mut shared_folders = Vec::with_capacity(folders.len());
    let mut handle_folders = Vec::with_capacity(folders.len());
    for folder in folders {
        let reconnecting = Arc::new(AtomicBool::new(false));
        let progress: Arc<Mutex<Option<HydrationProgress>>> = Arc::new(Mutex::new(None));
        shared_folders.push(TrayFolder {
            label: folder.label.clone(),
            root: folder.root.clone(),
            reconnecting: Arc::clone(&reconnecting),
            progress: Arc::clone(&progress),
        });
        handle_folders.push(TrayFolderState {
            reconnecting,
            progress,
        });
    }
    let shared = Arc::new(TrayShared {
        pause: Arc::clone(&pause),
        quit: Arc::clone(&quit),
        folders: shared_folders,
        last_status: Mutex::new(String::new()),
        taskbar_created,
    });

    {
        let mut active = ACTIVE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active.is_some() {
            return Err("托盘已经在运行".to_owned());
        }
        *active = Some(Arc::clone(&shared));
    }

    let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
    let thread_shared = Arc::clone(&shared);
    let join = match thread::Builder::new()
        .name("stc-tray".to_owned())
        .spawn(move || tray_thread(thread_shared, ready_tx))
    {
        Ok(join) => join,
        Err(e) => {
            clear_active();
            return Err(format!("启动托盘线程失败：{e}"));
        }
    };

    match ready_rx.recv() {
        Ok(Ok(hwnd)) => {
            let count = folders.len();
            if count == 1 {
                println!("[托盘] 图标已创建（双击打开同步文件夹，右键可暂停/恢复/退出）");
            } else {
                println!(
                    "[托盘] 图标已创建（{count} 个文件夹；双击打开第一个，右键可暂停/恢复/打开/退出）"
                );
            }
            Ok(TrayHandle {
                pause,
                quit,
                folders: handle_folders,
                hwnd,
                join: Some(join),
            })
        }
        Ok(Err(e)) => {
            let _ = join.join();
            clear_active();
            Err(e)
        }
        Err(_) => {
            // 线程没发结果就退出了（例如在创建窗口前 panic）。
            let _ = join.join();
            clear_active();
            Err("托盘线程启动时退出".to_owned())
        }
    }
}

fn tray_thread(shared: Arc<TrayShared>, ready: Sender<Result<isize, String>>) {
    match create_tray(&shared) {
        Ok(hwnd) => {
            let _ = ready.send(Ok(hwnd.0 as isize));
            run_message_loop();
            // 正常关窗时 WM_CLOSE 已经删过图标；这里再删一次无害，也覆盖异常退出路径。
            remove_tray_icon(hwnd);
        }
        Err(e) => {
            let _ = ready.send(Err(e));
        }
    }
    clear_active();
}

fn create_tray(shared: &TrayShared) -> Result<HWND, String> {
    let module = unsafe { GetModuleHandleW(None) }.map_err(|e| format!("取模块句柄失败：{e}"))?;
    let hinstance = HINSTANCE(module.0);
    let class_name = wide_nul(TRAY_WINDOW_CLASS);
    let window_title = wide_nul("SyncTClient Next");

    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // 重复启动（同一进程）时类已存在，忽略失败，让 CreateWindowExW 给出真实错误。
    let _ = unsafe { RegisterClassExW(&wc) };

    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(e) => return Err(format!("创建托盘窗口失败：{e}")),
    };

    if let Err(e) = add_tray_icon(hwnd, shared) {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(e);
    }

    let timer = unsafe { SetTimer(Some(hwnd), TRAY_TIMER_ID, TRAY_TIMER_MS, None) };
    if timer == 0 {
        // 定时器只影响 tooltip 刷新；失败时图标和菜单仍可用，但进度不会自动更新。
        eprintln!("[托盘] 警告：SetTimer 失败，进度不会自动刷新");
    }

    Ok(hwnd)
}

fn run_message_loop() {
    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !result.as_bool() {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn clear_active() {
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *active = None;
}

fn active_shared() -> Option<Arc<TrayShared>> {
    ACTIVE
        .lock()
        .ok()
        .and_then(|active| active.as_ref().map(Arc::clone))
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY_ICON => {
                // Shell 通知图标回调的 lParam 是鼠标消息（v0 风格）。
                let event = (lparam.0 as u32) & 0xFFFF;
                match event {
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        if let Some(shared) = active_shared() {
                            show_menu(hwnd, &shared);
                        }
                    }
                    WM_LBUTTONDBLCLK => {
                        if let Some(shared) = active_shared() {
                            open_folder(&shared, 0);
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                // 菜单项的 ID 在 wParam 的低 16 位。
                let command = wparam.0 & 0xFFFF;
                if let Some(shared) = active_shared() {
                    handle_command(hwnd, command, &shared);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TRAY_TIMER_ID {
                    if let Some(shared) = active_shared() {
                        refresh_tooltip(hwnd, &shared);
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                remove_tray_icon(hwnd);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => {
                if let Some(shared) = active_shared() {
                    if shared.taskbar_created != 0 && msg == shared.taskbar_created {
                        handle_taskbar_created(hwnd, &shared);
                        return LRESULT(0);
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

/// 添加托盘图标，并把 tooltip / 隐藏窗口标题设成当前状态。
///
/// 启动和 Explorer 重启后重建图标共用这一段，确保重建后仍显示暂停/水合状态。
fn add_tray_icon(hwnd: HWND, shared: &TrayShared) -> Result<(), String> {
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }
        .map_err(|e| format!("加载托盘图标失败：{e}"))?;
    let status = current_status(shared);
    let mut nid = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: icon,
        ..Default::default()
    };
    copy_wide(&mut nid.szTip, &status);

    if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
        return Err("添加托盘图标失败（Shell_NotifyIconW）".to_owned());
    }

    *shared
        .last_status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = status.clone();
    set_window_title(hwnd, &status);
    Ok(())
}

/// Explorer 重启后会广播 `TaskbarCreated`；旧图标随任务栏一起消失，这里把它重新加回来。
fn handle_taskbar_created(hwnd: HWND, shared: &TrayShared) {
    if shared.quit.load(Ordering::Relaxed) {
        return;
    }
    // 先删一次，保证重复广播或旧图标仍在时 NIM_ADD 也能幂等成功。
    remove_tray_icon(hwnd);
    match add_tray_icon(hwnd, shared) {
        Ok(()) => println!("[托盘] Explorer 已重启，图标已重新添加"),
        Err(e) => eprintln!("[托盘] Explorer 重启后重新添加图标失败：{e}"),
    }
}

/// 当前状态文字。单文件夹保持原来的格式；多文件夹聚合为「N 个文件夹」。
fn current_status(shared: &TrayShared) -> String {
    let paused = shared.pause.load(Ordering::Relaxed);
    if shared.folders.len() == 1 {
        let folder = &shared.folders[0];
        let reconnecting = folder.reconnecting.load(Ordering::Relaxed);
        let progress = folder
            .progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        return status_text(&folder.label, paused, reconnecting, progress.as_ref());
    }
    let states: Vec<(&str, bool, Option<HydrationProgress>)> = shared
        .folders
        .iter()
        .map(|folder| {
            let reconnecting = folder.reconnecting.load(Ordering::Relaxed);
            let progress = folder
                .progress
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            (folder.label.as_str(), reconnecting, progress)
        })
        .collect();
    aggregate_status(&states, paused)
}

/// 读引擎写入的进度并刷新 tooltip / 隐藏窗口标题。
///
/// 隐藏窗口标题与 tooltip 保持同一段文字，既是诊断信息，也让自动化测试能用
/// `GetWindowTextW` 读到当前状态（真正给用户看的是 tooltip）。
fn refresh_tooltip(hwnd: HWND, shared: &TrayShared) {
    let status = current_status(shared);
    {
        let mut last = shared
            .last_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *last == status {
            return;
        }
        *last = status.clone();
    }

    let mut nid = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    copy_wide(&mut nid.szTip, &status);
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    set_window_title(hwnd, &status);
}

fn set_window_title(hwnd: HWND, text: &str) {
    let wide = wide_nul(text);
    let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(wide.as_ptr())) };
}

fn show_menu(hwnd: HWND, shared: &TrayShared) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let paused = shared.pause.load(Ordering::Relaxed);
    let status = current_status(shared);

    append_menu_item(menu, MF_STRING | MF_GRAYED, 0, &status);
    append_menu_item(
        menu,
        MF_STRING,
        CMD_TOGGLE_PAUSE,
        if paused {
            "恢复同步"
        } else {
            "暂停同步"
        },
    );
    if shared.folders.len() == 1 {
        append_menu_item(menu, MF_STRING, CMD_OPEN_FOLDER, "打开同步文件夹");
    } else {
        for (index, folder) in shared.folders.iter().enumerate() {
            let text = format!("打开 {}", clip(&folder.label, 32));
            append_menu_item(menu, MF_STRING, CMD_OPEN_BASE + index, &text);
        }
    }
    append_menu_item(menu, MF_SEPARATOR, 0, "");
    append_menu_item(menu, MF_STRING, CMD_QUIT, "退出");

    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, cursor.x, cursor.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        // 让菜单在点击别处时能正常消失（TrackPopupMenu 的常规搭配）。
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }
}

fn append_menu_item(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    let wide = wide_nul(text);
    let _ = unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) };
}

fn handle_command(hwnd: HWND, command: usize, shared: &TrayShared) {
    match command {
        CMD_OPEN_FOLDER => open_folder(shared, 0),
        command if command >= CMD_OPEN_BASE => open_folder(shared, command - CMD_OPEN_BASE),
        CMD_TOGGLE_PAUSE => {
            let paused = !shared.pause.load(Ordering::Relaxed);
            shared.pause.store(paused, Ordering::Relaxed);
            if paused {
                println!("[托盘] 已暂停同步（后台同步/上传暂停；读取占位符仍按需水合）");
            } else {
                println!("[托盘] 已恢复同步");
            }
            refresh_tooltip(hwnd, shared);
        }
        CMD_QUIT => {
            println!("[托盘] 退出同步");
            shared.quit.store(true, Ordering::Relaxed);
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        _ => {}
    }
}

fn open_folder(shared: &TrayShared, index: usize) {
    let Some(folder) = shared.folders.get(index) else {
        eprintln!("[托盘] 打开同步文件夹失败：没有第 {index} 个文件夹");
        return;
    };
    match Command::new("explorer.exe").arg(&folder.root).spawn() {
        Ok(_) => println!("[托盘] 打开同步文件夹：{}", folder.root.display()),
        Err(e) => eprintln!("[托盘] 打开同步文件夹失败：{e}"),
    }
}

/// tooltip / 菜单 / 窗口标题共用的状态文字。
///
/// 暂停优先显示「已暂停同步」；其次是重连中；否则有进度显示「水合 <文件名> <百分比>」，
/// 没有就显示空闲。
fn status_text(
    label: &str,
    paused: bool,
    reconnecting: bool,
    progress: Option<&HydrationProgress>,
) -> String {
    let label = clip(label, 24);
    if paused {
        return format!("SyncTClient Next [{label}] - 已暂停同步");
    }
    if reconnecting {
        return format!("SyncTClient Next [{label}] - 重连中");
    }
    if let Some(progress) = progress {
        let name = clip(progress_base_name(progress), 40);
        let percent = progress_percent(progress);
        return format!("SyncTClient Next [{label}] - 水合 {name} {percent}%");
    }
    format!("SyncTClient Next [{label}] - 空闲")
}

fn progress_percent(progress: &HydrationProgress) -> i64 {
    let total = progress.total.max(0);
    let done = progress.done.clamp(0, total);
    if total > 0 {
        done.saturating_mul(100) / total
    } else {
        0
    }
}

fn progress_base_name(progress: &HydrationProgress) -> &str {
    progress.name.rsplit('/').next().unwrap_or(&progress.name)
}

/// 多文件夹时聚合显示：暂停 > 重连中（计数）> 第一个正在水合的文件夹 > 空闲。
fn aggregate_status(
    folders: &[(&str, bool, Option<HydrationProgress>)],
    paused: bool,
) -> String {
    let count = folders.len();
    let prefix = format!("SyncTClient Next [{count} 个文件夹]");
    if paused {
        return format!("{prefix} - 已暂停同步");
    }
    let reconnecting = folders
        .iter()
        .filter(|(_, reconnecting, _)| *reconnecting)
        .count();
    if reconnecting > 0 {
        return format!("{prefix} - 重连中 {reconnecting}/{count}");
    }
    if let Some((label, _, Some(progress))) = folders
        .iter()
        .find(|(_, _, progress)| progress.is_some())
    {
        let name = clip(&format!("{label}/{}", progress_base_name(progress)), 44);
        return format!("{prefix} - 水合 {name} {}%", progress_percent(progress));
    }
    format!("{prefix} - 空闲")
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// 注册系统广播消息名 `TaskbarCreated`；同一次登录会话里返回的消息号是稳定的。
fn register_taskbar_created_message() -> u32 {
    let name = wide_nul("TaskbarCreated");
    unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
}

fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把字符串写进定长 UTF-16 缓冲区，保证以 NUL 结尾；放不下时按 UTF-16 码元截断，
/// 不会把一个代理对从中间切开。`szTip` 有 128 个码元。
fn copy_wide(buffer: &mut [u16], text: &str) {
    buffer.fill(0);
    if buffer.is_empty() {
        return;
    }
    let limit = buffer.len() - 1;
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut count = units.len().min(limit);
    if count < units.len() && count > 0 && (0xD800..=0xDBFF).contains(&units[count - 1]) {
        count -= 1;
    }
    buffer[..count].copy_from_slice(&units[..count]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_shows_idle_pause_and_progress() {
        let idle = status_text("文档", false, false, None);
        assert!(idle.contains("文档") && idle.contains("空闲"), "{idle}");

        let progress = HydrationProgress {
            name: "dir/big.bin".to_owned(),
            done: 1_048_576,
            total: 4_194_304,
        };
        let hydrating = status_text("文档", false, false, Some(&progress));
        assert!(
            hydrating.contains("big.bin") && hydrating.contains("25%"),
            "{hydrating}"
        );
        // 暂停文案优先于进度（暂停只停后台同步，读占位符仍可水合，但状态先告诉用户已暂停）。
        let paused = status_text("文档", true, false, Some(&progress));
        assert!(paused.contains("已暂停同步"), "{paused}");
    }

    #[test]
    fn status_text_shows_reconnecting() {
        let progress = HydrationProgress {
            name: "big.bin".to_owned(),
            done: 1,
            total: 2,
        };
        let text = status_text("文档", false, true, Some(&progress));
        assert!(text.contains("重连中"), "{text}");
        let paused = status_text("文档", true, true, Some(&progress));
        assert!(
            paused.contains("已暂停同步"),
            "暂停状态优先于重连中：{paused}"
        );
    }

    #[test]
    fn aggregate_status_shows_counts_reconnecting_and_progress() {
        let progress = HydrationProgress {
            name: "dir/big.bin".to_owned(),
            done: 50,
            total: 100,
        };
        let reconnecting = [("文档", false, None), ("照片", true, None)];
        assert_eq!(
            aggregate_status(&reconnecting, false),
            "SyncTClient Next [2 个文件夹] - 重连中 1/2"
        );
        assert_eq!(
            aggregate_status(&reconnecting, true),
            "SyncTClient Next [2 个文件夹] - 已暂停同步"
        );
        let hydrating = [
            ("文档", false, None),
            ("照片", false, Some(progress.clone())),
        ];
        let text = aggregate_status(&hydrating, false);
        assert!(text.contains("水合 照片/big.bin 50%"), "{text}");
        let idle = [("文档", false, None), ("照片", false, None)];
        assert_eq!(
            aggregate_status(&idle, false),
            "SyncTClient Next [2 个文件夹] - 空闲"
        );
    }

    #[test]
    fn status_text_clamps_progress_and_clips_long_names() {
        let over = HydrationProgress {
            name: "x".repeat(100),
            done: 900,
            total: 100,
        };
        let text = status_text(&"l".repeat(100), false, false, Some(&over));
        assert!(text.contains("100%"), "{text}");
        assert!(text.contains('…'), "过长的名字应该被截断：{text}");

        let empty = HydrationProgress {
            name: "zero.bin".to_owned(),
            done: 0,
            total: 0,
        };
        assert!(status_text("p", false, false, Some(&empty)).contains("0%"));
    }

    #[test]
    fn copy_wide_always_nul_terminates_and_keeps_surrogate_pairs() {
        let mut buffer = [0xFFFFu16; 6];
        // 5 个 emoji = 10 个 UTF-16 码元，放不进 5 个码元 + NUL；不能切在代理对中间。
        copy_wide(&mut buffer, "😀😀😀😀😀");
        assert_eq!(buffer[5], 0);
        let used = buffer.iter().position(|&u| u == 0).unwrap();
        assert!(used <= 4, "最少要给 NUL 留 1 个码元：{buffer:?}");
        assert_eq!(used % 2, 0, "截断后不能留下半个代理对：{buffer:?}");
        assert!(
            (0xDC00..=0xDFFF).contains(&buffer[used - 1]),
            "截断后最后一个码元必须是低代理：{buffer:?}"
        );
    }

    #[test]
    fn taskbar_created_message_is_registered_and_stable() {
        let message = register_taskbar_created_message();
        assert_ne!(message, 0, "RegisterWindowMessageW 应返回有效消息号");
        assert_eq!(
            message,
            register_taskbar_created_message(),
            "同一个消息名应总是得到同一个消息号"
        );
    }
}
