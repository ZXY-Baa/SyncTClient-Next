//! 用 WinRT 的 `StorageProviderSyncRootManager` 注册同步根 —— 这是让 Shell 认识
//! 我们的那一步：导航栏节点、云状态图标、标准右键（下载 / 释放空间 / 始终保留）。
//!
//! 实测（Windows 11 26300）：未打包的进程也能直接 Register，不必做 sparse MSIX。
//! 老系统上若被拒，调用方会退回 `CfRegisterSyncRoot`（只有占位符/水合，没有 Shell UI）。

use std::path::Path;

use windows::core::{GUID, HSTRING};
use windows::Storage::Provider::{
    StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
    StorageProviderHydrationPolicyModifier, StorageProviderInSyncPolicy,
    StorageProviderPopulationPolicy, StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
};
use windows::Storage::StorageFolder;
use windows::Storage::Streams::DataWriter;

/// 和 cfapi.rs 里同一家 provider 的 GUID。
const PROVIDER_ID: GUID = GUID {
    data1: 0x9d3f_6a1c,
    data2: 0x4b2a,
    data3: 0x4e5b,
    data4: [0x9a, 0x7c, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
};

/// 默认图标：系统 imageres.dll 里的一朵云（可换成我们自己的 ico）。
pub const DEFAULT_ICON: &str = "%SystemRoot%\\system32\\imageres.dll,-1043";

/// 当前用户的 SID（同步根 ID 的惯例：`<Provider>!<SID>!<account>`）。
pub fn current_user_sid() -> String {
    let Ok(output) = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
    else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    // "机器\\用户","S-1-5-21-..."
    text.split(',')
        .nth(1)
        .map(|s| s.trim().trim_matches('"').trim().to_owned())
        .unwrap_or_default()
}

/// 这个 ID 已经注册过了吗？
pub fn is_registered(id: &str) -> bool {
    let Ok(roots) = StorageProviderSyncRootManager::GetCurrentSyncRoots() else {
        return false;
    };
    let Ok(len) = roots.Size() else {
        return false;
    };
    let wanted = HSTRING::from(id);
    for i in 0..len {
        if let Ok(info) = roots.GetAt(i) {
            if let Ok(rid) = info.Id() {
                if rid == wanted {
                    return true;
                }
            }
        }
    }
    false
}

/// 当前这条同步根注册用的水合策略；没注册或读不到就返回 None。
fn current_hydration_policy(id: &str) -> Option<StorageProviderHydrationPolicy> {
    StorageProviderSyncRootManager::GetSyncRootInformationForId(&HSTRING::from(id))
        .ok()
        .and_then(|info| info.HydrationPolicy().ok())
}

/// 用 WinRT 注册同步根。已经注册且水合策略正确就直接返回 Ok；
/// 旧策略（例如早期版本注册的 `Full`）会就地刷新为 `Progressive`。
pub fn register(
    root: &Path,
    id: &str,
    display_name: &str,
    icon_resource: &str,
    version: &str,
) -> Result<(), String> {
    let id_w = HSTRING::from(id);
    if is_registered(id) {
        let existing = current_hydration_policy(id);
        if existing == Some(StorageProviderHydrationPolicy::Progressive) {
            return Ok(());
        }
        println!(
            "[winfs] 同步根 {id} 已注册（水合策略 {existing:?}），升级为 Progressive"
        );
        // 同 ID 重新 Register 可以刷新注册信息（不先 Unregister，尽量不影响 Shell 状态）。
        match register_info(root, id, display_name, icon_resource, version) {
            Ok(()) => {
                if current_hydration_policy(id)
                    == Some(StorageProviderHydrationPolicy::Progressive)
                {
                    println!("[winfs] 同步根水合策略已刷新为 Progressive");
                    return Ok(());
                }
                println!("[winfs] 直接刷新后策略仍未变，改走 Unregister + Register");
            }
            Err(e) => {
                println!("[winfs] 直接刷新注册失败（{e}），改走 Unregister + Register");
            }
        }
        // WinRT 的 Unregister 不删同步根里的文件（与 CfUnregisterSyncRoot 不同）。
        StorageProviderSyncRootManager::Unregister(&id_w)
            .map_err(|e| format!("Unregister：{e}"))?;
    }

    register_info(root, id, display_name, icon_resource, version)?;
    if let Some(policy) = current_hydration_policy(id) {
        println!("[winfs] 同步根已注册（水合策略 {policy:?}）：{id}");
    }
    Ok(())
}

/// 构造注册信息并调 `Register`。
fn register_info(
    root: &Path,
    id: &str,
    display_name: &str,
    icon_resource: &str,
    version: &str,
) -> Result<(), String> {
    let path_text = root.to_string_lossy().into_owned();
    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(path_text.as_str()))
        .map_err(|e| format!("GetFolderFromPathAsync：{e}"))?
        .join()
        .map_err(|e| format!("GetFolderFromPathAsync.join：{e}"))?;

    let info = StorageProviderSyncRootInfo::new().map_err(|e| format!("new：{e}"))?;

    let setup = (|| -> windows::core::Result<()> {
        info.SetId(&HSTRING::from(id))?;
        info.SetPath(&folder)?;
        info.SetDisplayNameResource(&HSTRING::from(display_name))?;
        info.SetIconResource(&HSTRING::from(icon_resource))?;
        info.SetVersion(&HSTRING::from(version))?;
        // 按需水合：读多少先水合多少；Progressive 会在用户句柄仍打开时继续在后台补齐。
        info.SetHydrationPolicy(StorageProviderHydrationPolicy::Progressive)?;
        info.SetHydrationPolicyModifier(StorageProviderHydrationPolicyModifier::None)?;
        info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
        info.SetInSyncPolicy(StorageProviderInSyncPolicy::FileLastWriteTime)?;
        info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
        info.SetShowSiblingsAsGroup(false)?;
        info.SetProviderId(PROVIDER_ID)?;
        // Context 必填且非空。
        let writer = DataWriter::new()?;
        writer.WriteString(&HSTRING::from(path_text.as_str()))?;
        info.SetContext(&writer.DetachBuffer()?)?;
        Ok(())
    })();

    setup.map_err(|e| format!("构造 StorageProviderSyncRootInfo：{e}"))?;

    StorageProviderSyncRootManager::Register(&info).map_err(|e| format!("Register：{e}"))
}

/// 撤掉 WinRT 注册（会删掉注册表项和 CLSID；不删文件）。正常退出时**不要**调。
pub fn unregister(id: &str) -> Result<(), String> {
    StorageProviderSyncRootManager::Unregister(&HSTRING::from(id))
        .map_err(|e| format!("Unregister：{e}"))
}
