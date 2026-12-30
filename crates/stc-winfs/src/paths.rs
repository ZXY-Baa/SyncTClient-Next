//! 路径比较键：给配置校验和单实例互斥量用，避免大小写、`.`/`..` 和尾部分隔符
//! 让同一路径被当成两个不同目录。
//!
//! 只做**词法**归一化（转绝对路径、消解 `.`/`..`、Windows 语义下忽略大小写），
//! 不访问文件系统，也不解析符号链接/junction。真正挂载前仍由 `stc-mount` 创建目录并校验。

use std::path::{Component, Path, PathBuf};

/// 把路径转为绝对路径并消解 `.` / `..`（不解析符号链接）。
#[must_use]
pub fn normalize(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            // 根目录之上没有父目录（`C:\..` == `C:\`），pop 失败时忽略。
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        absolute
    } else {
        normalized
    }
}

/// 路径比较键：规范化后统一小写。配置和单实例保护面向 Windows，大小写不敏感。
#[must_use]
pub fn comparison_key(path: &Path) -> String {
    normalize(path).to_string_lossy().to_lowercase()
}

/// 两个路径是否相同或互相包含（按规范化后的路径组件判断，`sync` 不会包含 `sync2`）。
#[must_use]
pub fn overlap(a: &Path, b: &Path) -> bool {
    let a = comparison_key(a);
    let b = comparison_key(b);
    let a = Path::new(&a);
    let b = Path::new(&b);
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> PathBuf {
        std::env::temp_dir().join("stc-paths-unit-test")
    }

    #[test]
    fn normalize_resolves_dot_segments() {
        let base = base();
        let messy = base
            .join("a")
            .join("b")
            .join("..")
            .join("c")
            .join(".");
        let clean = base.join("a").join("c");
        assert_eq!(normalize(&messy), normalize(&clean));
        assert!(normalize(&messy).is_absolute());
    }

    #[test]
    fn comparison_key_ignores_case_trailing_separator_and_dot_segments() {
        let base = base();
        let docs = base.join("Docs");
        let same = base
            .join("other")
            .join("..")
            .join("docs");
        let trailing = PathBuf::from(format!(
            "{}{}",
            docs.display(),
            std::path::MAIN_SEPARATOR
        ));
        assert_eq!(comparison_key(&docs), comparison_key(&same));
        assert_eq!(comparison_key(&docs), comparison_key(&trailing));
        assert_eq!(comparison_key(Path::new("relative")), comparison_key(Path::new("RELATIVE")));
    }

    #[test]
    fn overlap_uses_path_components() {
        let base = base();
        let docs = base.join("docs");
        let nested = docs.join("nested");
        let sibling = base.join("docs2");
        assert!(overlap(&docs, &docs));
        assert!(overlap(&docs, &nested));
        assert!(overlap(&nested, &docs));
        assert!(!overlap(&docs, &sibling));
        assert!(!overlap(&sibling, &docs));
    }
}
