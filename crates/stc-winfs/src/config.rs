//! `stc-mount --config` 使用的简单配置文件（不引额外依赖）。
//!
//! 格式是纯文本的 key = value，每个文件夹一个 `[folder "显示名"]` 段：
//!
//! ```text
//! # 顶层配置必须写在第一个 [folder] 之前
//! tray = true
//! state_dir = D:\SyncTClientNext\state
//! cache_mb = 100
//!
//! [folder "文档"]
//! # Syncthing 文件夹 ID（也用于索引库/同步根）
//! id = docs
//! addr = 127.0.0.1:22000
//! path = D:\Sync\文档
//! # 可选：固定对端设备
//! # peer = <DeviceId>
//! # 可选：独立身份/状态目录
//! # dir = D:\SyncTClientNext\docs-state
//! # 可选：覆盖顶层默认值
//! # cache_mb = 200
//! ```
//!
//! 每个文件夹使用独立身份/状态目录（默认 `<state_dir>\<id>`）：不同文件夹会作为不同本机
//! DeviceId 出现在对端，需要分别配对。相对路径以配置文件所在目录为基准。
//! 注释只能整行写（`#` 或 `;` 开头）；值里的 `#` 不会被当成注释。
//!
//! 校验规则：folder `id` 不区分大小写唯一，不能是 `.`/`..`、不能以点结尾，也不能使用
//! Windows 保留设备名；各文件夹的同步根与状态目录按规范化路径（小写、消解 `.`/`..`）
//! 比较，不能重复或互相包含，状态目录不能与同步根重叠。路径比较只做词法归一化，
//! 不解析符号链接/junction。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use stc_protocol::DeviceId;

use crate::paths;

/// 一个已解析、路径已解析为绝对/配置目录相对的文件夹条目。
#[derive(Debug, Clone, PartialEq)]
pub struct FolderConfig {
    /// Syncthing 文件夹 ID（不区分大小写唯一；用于索引库名和同步根 ID）。
    pub id: String,
    /// 显示名（托盘/日志用）。
    pub label: String,
    /// 对端 BEP 地址（host:port）。
    pub addr: String,
    /// 本地同步根目录。
    pub path: PathBuf,
    /// 本文件夹的身份/状态目录（每个文件夹独立，不能与别的文件夹共用）。
    pub state_dir: PathBuf,
    /// 可选：固定期望的对端 DeviceId。
    pub peer: Option<DeviceId>,
    /// 缓存上限（MiB）；0 = 不限。
    pub cache_mb: f64,
}

/// 一份完整的应用配置。
#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    /// 是否显示托盘（配置模式默认 true）。
    pub tray: bool,
    pub folders: Vec<FolderConfig>,
}

#[derive(Debug, Default)]
struct RawFolder {
    label: String,
    line: usize,
    id: Option<String>,
    addr: Option<String>,
    path: Option<PathBuf>,
    dir: Option<PathBuf>,
    peer: Option<DeviceId>,
    cache_mb: Option<f64>,
}

/// 从文本解析配置；`config_dir` 用来解析相对路径。
pub fn parse_config(text: &str, config_dir: &Path) -> Result<AppConfig, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let config_dir = config_dir.to_path_buf();

    let mut tray = true;
    let mut top_state_dir: Option<PathBuf> = None;
    let mut default_cache_mb = 0.0f64;
    let mut folders: Vec<FolderConfig> = Vec::new();
    let mut current: Option<RawFolder> = None;
    let mut in_folder = false;

    for (index, raw_line) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return Err(format!("第 {line_no} 行：段头少了右方括号"));
            };
            let inner = inner.trim();
            let Some(rest) = inner.strip_prefix("folder") else {
                return Err(format!(
                    "第 {line_no} 行：只支持 [folder \"显示名\"] 段（收到 [{inner}]）"
                ));
            };
            if !rest.starts_with(char::is_whitespace) {
                return Err(format!(
                    "第 {line_no} 行：只支持 [folder \"显示名\"] 段（收到 [{inner}]）"
                ));
            }
            if let Some(folder) = current.take() {
                folders.push(finish_folder(folder, &config_dir, top_state_dir.as_deref(), default_cache_mb)?);
            }
            let label = parse_scalar(rest.trim());
            if label.is_empty() {
                return Err(format!("第 {line_no} 行：folder 段缺少显示名"));
            }
            in_folder = true;
            current = Some(RawFolder {
                label,
                line: line_no,
                ..Default::default()
            });
            continue;
        }

        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err(format!("第 {line_no} 行：应为 key = value 或 [folder \"名\"]"));
        };
        let key = raw_key.trim();
        let value = parse_scalar(raw_value.trim());
        if key.is_empty() {
            return Err(format!("第 {line_no} 行：缺少配置项名"));
        }

        if let Some(folder) = current.as_mut() {
            match key {
                "id" => folder.id = Some(value),
                "addr" => folder.addr = Some(value),
                "path" => folder.path = Some(PathBuf::from(value)),
                "dir" => folder.dir = Some(PathBuf::from(value)),
                "peer" => {
                    let peer = value
                        .parse::<DeviceId>()
                        .map_err(|e| format!("第 {line_no} 行：peer 不是合法 DeviceId：{e}"))?;
                    folder.peer = Some(peer);
                }
                "cache_mb" => folder.cache_mb = Some(parse_cache_mb(&value, line_no)?),
                other => {
                    return Err(format!(
                        "第 {line_no} 行：文件夹段不认识配置项 {other}"
                    ));
                }
            }
        } else if in_folder {
            return Err(format!(
                "第 {line_no} 行：顶层配置必须写在第一个 [folder] 之前（或在 folder 段内）"
            ));
        } else {
            match key {
                "tray" => tray = parse_bool(&value, line_no)?,
                "state_dir" | "state-dir" => top_state_dir = Some(PathBuf::from(value)),
                "cache_mb" | "cache-mb" => default_cache_mb = parse_cache_mb(&value, line_no)?,
                other => return Err(format!("第 {line_no} 行：顶层不认识配置项 {other}")),
            }
        }
    }

    if let Some(folder) = current.take() {
        folders.push(finish_folder(folder, &config_dir, top_state_dir.as_deref(), default_cache_mb)?);
    }
    if folders.is_empty() {
        return Err("配置里至少要有一个 [folder \"显示名\"] 段".to_owned());
    }
    let mut ids = HashSet::new();
    let mut labels = HashSet::new();
    for folder in &folders {
        if !ids.insert(folder.id.to_ascii_lowercase()) {
            return Err(format!(
                "文件夹 id 重复（不区分大小写）：{}",
                folder.id
            ));
        }
        if !labels.insert(folder.label.clone()) {
            return Err(format!("文件夹显示名重复：{}", folder.label));
        }
    }
    validate_path_layout(&folders)?;
    Ok(AppConfig { tray, folders })
}

/// 读取并解析配置文件。相对路径以配置文件所在目录为基准。
pub fn load_config(path: &Path) -> Result<AppConfig, String> {
    let absolute = std::path::absolute(path)
        .map_err(|e| format!("配置路径不对（{}）：{e}", path.display()))?;
    let config_dir = absolute.parent().unwrap_or_else(|| Path::new("."));
    let text = std::fs::read_to_string(&absolute)
        .map_err(|e| format!("读配置失败（{}）：{e}", absolute.display()))?;
    parse_config(&text, config_dir).map_err(|e| format!("{}：{e}", absolute.display()))
}

fn finish_folder(
    raw: RawFolder,
    config_dir: &Path,
    top_state_dir: Option<&Path>,
    default_cache_mb: f64,
) -> Result<FolderConfig, String> {
    let line = raw.line;
    let id = raw
        .id
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("第 {line} 行：文件夹段缺少 id"))?;
    validate_folder_id(&id, line)?;
    let addr = raw
        .addr
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("第 {line} 行：文件夹段缺少 addr"))?;
    let path = raw
        .path
        .filter(|v| !v.as_os_str().is_empty())
        .ok_or_else(|| format!("第 {line} 行：文件夹段缺少 path"))?;
    let path = resolve_path(config_dir, path);

    let base_state_dir = match top_state_dir {
        Some(dir) => resolve_path(config_dir, dir.to_path_buf()),
        None => config_dir.join("state"),
    };
    let state_dir = match raw.dir {
        Some(dir) => resolve_path(config_dir, dir),
        None => base_state_dir.join(&id),
    };

    Ok(FolderConfig {
        id,
        label: raw.label,
        addr,
        path,
        state_dir,
        peer: raw.peer,
        cache_mb: raw.cache_mb.unwrap_or(default_cache_mb),
    })
}

fn resolve_path(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn parse_scalar(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 {
        let bytes = raw.as_bytes();
        if (bytes[0] == b'"' && bytes[raw.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[raw.len() - 1] == b'\'')
        {
            return raw[1..raw.len() - 1].to_owned();
        }
    }
    raw.to_owned()
}

fn parse_bool(value: &str, line: usize) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("第 {line} 行：不是布尔值（{value}）")),
    }
}

fn parse_cache_mb(value: &str, line: usize) -> Result<f64, String> {
    match value.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => Ok(n),
        _ => Err(format!("第 {line} 行：cache_mb 必须是非负数字（{value}）")),
    }
}

fn validate_folder_id(id: &str, line: usize) -> Result<(), String> {
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "第 {line} 行：id 只能用英文字母、数字、点、下划线和连字符（收到 {id}）"
        ));
    }
    if id == "." || id == ".." {
        return Err(format!(
            "第 {line} 行：文件夹 id 不能是 . 或 ..（会让默认状态目录逃出 state_dir）"
        ));
    }
    if id.ends_with('.') {
        return Err(format!(
            "第 {line} 行：文件夹 id 不能以点结尾（Windows 会忽略末尾的点）"
        ));
    }
    if is_windows_reserved_device_name(id) {
        return Err(format!(
            "第 {line} 行：文件夹 id 不能使用 Windows 保留设备名（{id}）"
        ));
    }
    Ok(())
}

/// Windows 保留设备名在任意扩展名前都不能作为目录名（例如 `CON`、`NUL.txt`、`COM1`）。
fn is_windows_reserved_device_name(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or(id).to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(stem.as_bytes()[3], b'1'..=b'9')
}

fn validate_path_layout(folders: &[FolderConfig]) -> Result<(), String> {
    for (index, folder) in folders.iter().enumerate() {
        if paths::overlap(&folder.path, &folder.state_dir) {
            return Err(format!(
                "文件夹「{}」的同步根与状态目录不能相同或互相包含：{} / {}",
                folder.label,
                folder.path.display(),
                folder.state_dir.display()
            ));
        }
        for other in &folders[index + 1..] {
            if paths::overlap(&folder.path, &other.path) {
                return Err(format!(
                    "同步根路径重复或嵌套：文件夹「{}」({}) 与「{}」({})",
                    folder.label,
                    folder.path.display(),
                    other.label,
                    other.path.display()
                ));
            }
            if paths::overlap(&folder.state_dir, &other.state_dir) {
                return Err(format!(
                    "状态目录重复或嵌套（每个文件夹必须有独立身份/状态目录）：文件夹「{}」({}) 与「{}」({})",
                    folder.label,
                    folder.state_dir.display(),
                    other.label,
                    other.state_dir.display()
                ));
            }
            if paths::overlap(&folder.path, &other.state_dir)
                || paths::overlap(&folder.state_dir, &other.path)
            {
                return Err(format!(
                    "同步根与状态目录不能互相包含：文件夹「{}」({} / {}) 与「{}」({} / {})",
                    folder.label,
                    folder.path.display(),
                    folder.state_dir.display(),
                    other.label,
                    other.path.display(),
                    other.state_dir.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    const TEST_CONFIG_DIR: &str = r"D:\SyncTClientNext\config";
    #[cfg(not(windows))]
    const TEST_CONFIG_DIR: &str = "/SyncTClientNext/config";

    fn parse(text: &str) -> Result<AppConfig, String> {
        parse_config(text, Path::new(TEST_CONFIG_DIR))
    }

    #[test]
    fn parses_multiple_folders_and_defaults() {
        // 配置解析本身跨平台；测试用平台原生绝对路径，Windows 上仍覆盖盘符与反斜杠写法。
        let (root, sync, sep) = if cfg!(windows) {
            (r"D:\SyncTClientNext", r"D:\Sync", '\\')
        } else {
            ("/SyncTClientNext", "/Sync", '/')
        };
        let text = format!(
            r#"
            # 注释
            tray = true
            state_dir = {root}{sep}state
            cache_mb = 100

            [folder "文档"]
            id = docs
            addr = 127.0.0.1:22000
            path = {sync}{sep}文档

            [folder "照片"]
            id = photos
            addr = 127.0.0.1:22000
            path = {sync}{sep}照片
            dir = {root}{sep}photos-state
            peer = BRYVYRF-CLU6AVO-B35LO2T-5JC65WI-GBGIL5M-CMG7X3L-24ZAOK4-ZNSR6QT
            cache_mb = 0
            "#,
        );
        let cfg = parse(&text).unwrap();
        assert!(cfg.tray);
        assert_eq!(cfg.folders.len(), 2);
        let docs = &cfg.folders[0];
        assert_eq!(docs.label, "文档");
        assert_eq!(docs.id, "docs");
        assert_eq!(docs.addr, "127.0.0.1:22000");
        assert_eq!(docs.path, Path::new(sync).join("文档"));
        assert_eq!(docs.state_dir, Path::new(root).join("state").join("docs"));
        assert_eq!(docs.peer, None);
        assert_eq!(docs.cache_mb, 100.0);
        let photos = &cfg.folders[1];
        assert_eq!(photos.state_dir, Path::new(root).join("photos-state"));
        assert!(photos.peer.is_some());
        assert_eq!(photos.cache_mb, 0.0);
    }

    #[test]
    fn resolves_relative_paths_against_config_directory() {
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let text = format!(
            r#"
            tray = false
            state_dir = state
            [folder '测试']
            id = test_docs
            addr = localhost:22000
            path = data{sep}docs
            dir = identities{sep}test
            cache_mb = 1.5
            "#,
        );
        let cfg = parse(&text).unwrap();
        assert!(!cfg.tray);
        let f = &cfg.folders[0];
        assert_eq!(f.label, "测试");
        let base = Path::new(TEST_CONFIG_DIR);
        assert_eq!(f.path, base.join("data").join("docs"));
        assert_eq!(f.state_dir, base.join("identities").join("test"));
        assert_eq!(f.cache_mb, 1.5);
    }

    #[test]
    fn reports_missing_and_duplicate_fields() {
        let missing_path = parse(
            r#"
            [folder "a"]
            id = docs
            addr = 127.0.0.1:22000
            "#,
        )
        .unwrap_err();
        assert!(missing_path.contains("缺少 path"), "{missing_path}");

        let missing_addr = parse(
            r#"
            [folder "a"]
            id = docs
            path = D:\Sync\docs
            "#,
        )
        .unwrap_err();
        assert!(missing_addr.contains("缺少 addr"), "{missing_addr}");

        let duplicate_id = parse(
            r#"
            [folder "a"]
            id = same
            addr = a:1
            path = D:\a
            [folder "b"]
            id = same
            addr = a:1
            path = D:\b
            "#,
        )
        .unwrap_err();
        assert!(duplicate_id.contains("重复"), "{duplicate_id}");

        let duplicate_label = parse(
            r#"
            [folder "同名"]
            id = one
            addr = a:1
            path = D:\a
            [folder "同名"]
            id = two
            addr = a:1
            path = D:\b
            "#,
        )
        .unwrap_err();
        assert!(duplicate_label.contains("显示名重复"), "{duplicate_label}");
    }

    #[test]
    fn rejects_invalid_values_and_unknown_keys() {
        let cases = [
            ("tray = maybe\n[folder \"a\"]\nid = a\naddr = a:1\npath = p\n", "布尔值"),
            ("cache_mb = -1\n[folder \"a\"]\nid = a\naddr = a:1\npath = p\n", "非负数字"),
            ("wat = 1\n[folder \"a\"]\nid = a\naddr = a:1\npath = p\n", "顶层不认识"),
            ("[folder \"a\"]\nid = a\naddr = a:1\npath = p\npeer = nope\n", "DeviceId"),
            ("[folder \"a\"]\nid = bad/id\naddr = a:1\npath = p\n", "id 只能用"),
            ("[folder \"a\"]\nid = a\naddr = a:1\npath = p\nfoo = 1\n", "文件夹段不认识"),
            (
                "[folder \"a\"]\nid = a\naddr = a:1\npath = p\n[folder \"b\"]\nid = b\naddr = a:1\npath = p\ntray = false\n",
                "文件夹段不认识",
            ),
            ("[app]\ntray = true\n", "只支持"),
            ("[folder \"a\"]\nid = a\naddr = a:1\npath = p\n", ""),
        ];
        // 最后一项是合法配置；前面每项都应报错。
        assert!(parse(cases.last().unwrap().0).is_ok());
        for (text, expected) in &cases[..cases.len() - 1] {
            let err = parse(text).unwrap_err();
            assert!(err.contains(expected), "期望包含 {expected}，实际：{err}");
        }
        assert!(parse("tray = true\n").unwrap_err().contains("至少"));
    }

    #[test]
    fn rejects_unsafe_or_case_duplicate_folder_ids() {
        let single = |id: &str| {
            parse(&format!(
                "[folder \"a\"]\nid = {id}\naddr = a:1\npath = p\n"
            ))
        };
        for (id, expected) in [
            (".", "不能是 . 或 .."),
            ("..", "不能是 . 或 .."),
            ("docs.", "不能以点结尾"),
            ("CON", "保留设备名"),
            ("nul.txt", "保留设备名"),
            ("COM1", "保留设备名"),
        ] {
            let err = single(id).unwrap_err();
            assert!(err.contains(expected), "id={id} 期望包含 {expected}，实际：{err}");
        }
        for id in ["_docs", "a.b-c_1", ".hidden"] {
            assert!(single(id).is_ok(), "id={id} 应该被接受");
        }

        let duplicate = parse(
            r#"
            [folder "大写"]
            id = Docs
            addr = a:1
            path = a
            dir = state-a
            [folder "小写"]
            id = docs
            addr = a:1
            path = b
            dir = state-b
            "#,
        )
        .unwrap_err();
        assert!(
            duplicate.contains("id 重复（不区分大小写）"),
            "{duplicate}"
        );
    }

    #[test]
    fn rejects_duplicate_nested_or_overlapping_paths() {
        fn folder(id: &str, label: &str, root: &Path, state: &Path) -> String {
            format!(
                "[folder \"{label}\"]\nid = {id}\naddr = a:1\npath = {}\ndir = {}\n",
                root.display(),
                state.display()
            )
        }
        let base = std::env::temp_dir().join("stc-config-layout-test");
        let case_a = folder(
            "a",
            "A",
            &base.join("Sync").join("Docs"),
            &base.join("state-a"),
        );
        let case_b = folder(
            "b",
            "B",
            &base.join("sync").join("other").join("..").join("docs"),
            &base.join("state-b"),
        );
        let err = parse(&format!("{case_a}{case_b}")).unwrap_err();
        assert!(err.contains("同步根路径重复或嵌套"), "{err}");

        let nested = format!(
            "{}{}",
            folder("a", "A", &base.join("root"), &base.join("state-a")),
            folder(
                "b",
                "B",
                &base.join("root").join("sub"),
                &base.join("state-b")
            )
        );
        let err = parse(&nested).unwrap_err();
        assert!(err.contains("同步根路径重复或嵌套"), "{err}");

        let duplicate_states = format!(
            "{}{}",
            folder("a", "A", &base.join("root-a"), &base.join("State").join("one")),
            folder(
                "b",
                "B",
                &base.join("root-b"),
                &base.join("state").join("x").join("..").join("one")
            )
        );
        let err = parse(&duplicate_states).unwrap_err();
        assert!(err.contains("状态目录重复或嵌套"), "{err}");

        let self_overlap = folder(
            "a",
            "A",
            &base.join("root"),
            &base.join("root").join("state"),
        );
        let err = parse(&self_overlap).unwrap_err();
        assert!(err.contains("同步根与状态目录不能相同或互相包含"), "{err}");

        let cross_overlap = format!(
            "{}{}",
            folder("a", "A", &base.join("shared"), &base.join("state-a")),
            folder(
                "b",
                "B",
                &base.join("root-b"),
                &base.join("shared").join("state-b")
            )
        );
        let err = parse(&cross_overlap).unwrap_err();
        assert!(err.contains("同步根与状态目录不能互相包含"), "{err}");

        let valid = format!(
            "{}{}",
            folder("a", "A", &base.join("root-a"), &base.join("state-a")),
            folder("b", "B", &base.join("root-b"), &base.join("state-b"))
        );
        assert!(parse(&valid).is_ok());
    }

    #[test]
    fn load_config_reads_file_relative_to_its_directory() {
        let dir = std::env::temp_dir().join(format!("stc-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.conf");
        std::fs::write(
            &path,
            "\u{feff}[folder \"docs\"]\nid = docs\naddr = localhost:22000\npath = data\n",
        )
        .unwrap();
        let cfg = load_config(&path).unwrap();
        assert!(cfg.tray);
        assert_eq!(cfg.folders[0].path, dir.join("data"));
        assert_eq!(cfg.folders[0].state_dir, dir.join("state").join("docs"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
