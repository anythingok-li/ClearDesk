use std::path::Path;

/// 归一化路径字符串（用于跨平台无关的大小写与分隔符去重比对）
pub fn normalize_path(path: &str) -> String {
    path.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_lowercase()
}

pub fn display_name_from_path(path: &str) -> String {
    let p = Path::new(path);
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        if !stem.is_empty() {
            return stem.to_string();
        }
    }
    if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    path.to_string()
}

/// 统一条目显示名规则：文件夹保留完整目录名（避免 `v1.2` 被误截扩展名）；
/// 文件默认去掉扩展名，`show_extensions == true` 时对非 `.lnk`/`.url` 普通文件保留完整文件名
pub fn display_name_for_entry(path: &Path, is_dir: bool, fallback: &str) -> String {
    display_name_for_entry_opts(path, is_dir, fallback, false)
}

pub fn display_name_for_entry_opts(
    path: &Path,
    is_dir: bool,
    fallback: &str,
    show_extensions: bool,
) -> String {
    if crate::config::is_recycle_bin_target(fallback)
        || crate::config::is_recycle_bin_target(&path.to_string_lossy())
    {
        return "回收站".to_string();
    }
    if is_dir {
        return path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
            .to_string();
    }
    if show_extensions {
        let ext_lower = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext_lower.as_str(), "lnk" | "url") {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    let s = path.to_string_lossy();
    let name = display_name_from_path(&s);
    if name.is_empty() {
        fallback.to_string()
    } else {
        name
    }
}

pub fn file_type_label(path: &str, is_dir: bool) -> String {
    if crate::config::is_recycle_bin_target(path) {
        return "系统项目".to_string();
    }
    if is_dir {
        return "文件夹".to_string();
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "lnk" | "exe" | "url" => "应用".to_string(),
        "" => "文件".to_string(),
        other => format!(".{}", other),
    }
}

pub fn reorder_vec_item<T>(list: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from == to || from >= list.len() || to >= list.len() {
        return false;
    }
    let item = list.remove(from);
    list.insert(to, item);
    true
}

/// 桌面与文件夹扫描统一忽略系统元数据与点开头隐藏文件
pub fn is_ignored_desktop_file(name: &str) -> bool {
    is_ignored_desktop_file_opts(name, false)
}

pub fn is_ignored_desktop_file_opts(name: &str, show_dot_files: bool) -> bool {
    if name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db")
        || name == "."
        || name == ".."
    {
        return true;
    }
    !show_dot_files && name.starts_with('.')
}

/// 判断是否为远程 UNC 路径（如 `\\server\share\...` 或 `\\?\UNC\...`）
pub fn is_unc_path(path: &str) -> bool {
    let trimmed = path.trim().trim_matches('"');
    let norm = trimmed.replace('/', "\\");
    if norm.to_ascii_lowercase().starts_with(r"\\?\unc\") {
        return true;
    }
    norm.starts_with(r"\\") && !norm.starts_with(r"\\?\") && !norm.starts_with(r"\\.\")
}

/// 严格校验 Windows 文件/文件夹名称合法性，防非法字符、控制字符、尾随点/空格与保留设备名
pub fn validate_windows_filename(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("名称不能为空");
    }
    if trimmed == "." || trimmed == ".." {
        return Err("名称不能为 . 或 ..");
    }
    if trimmed.encode_utf16().count() > 255 {
        return Err("名称长度超过 Windows 255 字符上限");
    }
    if trimmed.ends_with('.') {
        return Err("名称不能以英文句点 . 结尾");
    }
    if trimmed
        .chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("名称不能包含控制字符或 \\ / : * ? \" < > | 等非法字符");
    }
    let stem = match trimmed.split('.').next() {
        Some(s) => s.trim_end(),
        None => trimmed,
    };
    let upper = stem.to_ascii_uppercase();
    let is_reserved = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    if is_reserved {
        return Err("名称不能使用 Windows 保留设备名（如 CON / PRN / AUX / NUL / COM1 / LPT1）");
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_filename_validator_rejects_reserved_and_edge_cases() {
        assert!(validate_windows_filename("正常文件.txt").is_ok());
        assert!(validate_windows_filename(".gitignore").is_ok());
        assert!(validate_windows_filename("report.v2").is_ok());
        assert!(validate_windows_filename("console.txt").is_ok());

        assert!(validate_windows_filename("").is_err());
        assert!(validate_windows_filename("   ").is_err());
        assert!(validate_windows_filename(".").is_err());
        assert!(validate_windows_filename("..").is_err());
        assert!(validate_windows_filename("bad.").is_err());
        assert!(validate_windows_filename("a/b").is_err());
        assert!(validate_windows_filename("a:b").is_err());
        assert!(validate_windows_filename("a\tb").is_err());
        assert!(validate_windows_filename("CON").is_err());
        assert!(validate_windows_filename("nul.txt").is_err());
        assert!(validate_windows_filename("COM1.log").is_err());
        assert!(validate_windows_filename("lpt9").is_err());
    }

    #[test]
    fn unc_path_detector_handles_network_and_local_paths() {
        assert!(is_unc_path(r"\\server\share\tool.exe"));
        assert!(is_unc_path(r"//server/share/tool.exe"));
        assert!(is_unc_path(r"\\?\UNC\server\share\tool.exe"));
        assert!(!is_unc_path(r"C:\Windows\System32\cmd.exe"));
        assert!(!is_unc_path(r"D:\Tools\app.lnk"));
    }

    #[test]
    fn ignored_desktop_file_filters_system_and_dotfiles() {
        assert!(is_ignored_desktop_file("desktop.ini"));
        assert!(is_ignored_desktop_file("Desktop.INI"));
        assert!(is_ignored_desktop_file("Thumbs.db"));
        assert!(is_ignored_desktop_file(".DS_Store"));
        assert!(!is_ignored_desktop_file("notes.md"));

        // 开启 show_dot_files 后允许 .env / .gitignore，但依然过滤系统隐藏文件
        assert!(!is_ignored_desktop_file_opts(".env", true));
        assert!(!is_ignored_desktop_file_opts(".gitignore", true));
        assert!(is_ignored_desktop_file_opts("desktop.ini", true));
        assert!(is_ignored_desktop_file_opts("Thumbs.db", true));
        assert!(is_ignored_desktop_file_opts(".env", false));
    }

    #[test]
    fn display_name_opts_toggles_extensions_and_filename_enforces_255_utf16() {
        let p = Path::new(r"C:\Work\report.pdf");
        assert_eq!(display_name_for_entry_opts(p, false, "report.pdf", false), "report");
        assert_eq!(display_name_for_entry_opts(p, false, "report.pdf", true), "report.pdf");
        let lnk = Path::new(r"C:\Work\Chrome.lnk");
        assert_eq!(display_name_for_entry_opts(lnk, false, "Chrome.lnk", true), "Chrome");

        let ok_255 = "a".repeat(255);
        let too_long_256 = "a".repeat(256);
        assert!(validate_windows_filename(&ok_255).is_ok());
        assert!(validate_windows_filename(&too_long_256).is_err());
    }
}
