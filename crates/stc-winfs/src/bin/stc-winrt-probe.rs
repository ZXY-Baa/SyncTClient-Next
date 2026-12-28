//! 探针：不打包能不能调 WinRT 的 StorageProviderSyncRootManager.Register？
//!
//! 用法：stc-winrt-probe <目录> <同步根 ID> [--unregister]
//! 同步根 ID 形状：<Provider>!<SID>!<account>，例如
//!   SyncTClientNext!S-1-5-21-...-1000!probe

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    use windows::core::{GUID, HSTRING};
    use windows::Storage::Provider::{
        StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
        StorageProviderHydrationPolicyModifier, StorageProviderInSyncPolicy,
        StorageProviderPopulationPolicy, StorageProviderSyncRootInfo,
        StorageProviderSyncRootManager,
    };
    use windows::Storage::StorageFolder;
    use windows::Storage::Streams::DataWriter;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("用法：stc-winrt-probe <目录> <同步根 ID> [--unregister]");
        return ExitCode::from(2);
    }
    let path = &args[0];
    let id = HSTRING::from(&args[1]);

    if args.get(2).map(String::as_str) == Some("--unregister") {
        match StorageProviderSyncRootManager::Unregister(&id) {
            Ok(()) => {
                println!("Unregister OK: {}", args[1]);
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("Unregister 失败: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let folder = match StorageFolder::GetFolderFromPathAsync(&HSTRING::from(path)) {
        Ok(op) => match op.join() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("GetFolderFromPathAsync.get 失败: {e}");
                return ExitCode::from(1);
            }
        },
        Err(e) => {
            eprintln!("GetFolderFromPathAsync 失败: {e}");
            return ExitCode::from(1);
        }
    };

    let info = match StorageProviderSyncRootInfo::new() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("StorageProviderSyncRootInfo::new 失败: {e}");
            return ExitCode::from(1);
        }
    };

    let setup = (|| -> windows::core::Result<()> {
        info.SetId(&id)?;
        info.SetPath(&folder)?;
        info.SetDisplayNameResource(&HSTRING::from("SyncTClient Next - probe"))?;
        info.SetIconResource(&HSTRING::from("%SystemRoot%\\system32\\imageres.dll,-1043"))?;
        info.SetVersion(&HSTRING::from("0.1.0"))?;
        info.SetHydrationPolicy(StorageProviderHydrationPolicy::Progressive)?;
        info.SetHydrationPolicyModifier(StorageProviderHydrationPolicyModifier::None)?;
        info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
        info.SetInSyncPolicy(StorageProviderInSyncPolicy::FileLastWriteTime)?;
        info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
        info.SetShowSiblingsAsGroup(false)?;
        info.SetProviderId(GUID {
            data1: 0x9d3f_6a1c,
            data2: 0x4b2a,
            data3: 0x4e5b,
            data4: [0x9a, 0x7c, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
        })?;
        // Context 必填且非空。
        let writer = DataWriter::new()?;
        writer.WriteString(&HSTRING::from(path))?;
        let buffer = writer.DetachBuffer()?;
        info.SetContext(&buffer)?;
        Ok(())
    })();

    if let Err(e) = setup {
        eprintln!("构造 StorageProviderSyncRootInfo 失败: {e}");
        return ExitCode::from(1);
    }

    match StorageProviderSyncRootManager::Register(&info) {
        Ok(()) => {
            println!("Register OK: {}", args[1]);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Register 失败: {e}  (HRESULT {:#x})", e.code().0 as u32);
            ExitCode::from(1)
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("stc-winrt-probe 只能在 Windows 上运行");
    ExitCode::from(2)
}
