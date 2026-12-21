use std::cell::Cell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_COPY_ALLOWED, MOVE_FILE_FLAGS,
};
use windows::Win32::System::Registry::{
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, IsWindowVisible};

use super::{from_wide_slice, to_wide};
use crate::util::normalize_path;
use crate::win32_raii::OwnedRegKey;

fn tray_class_wide() -> &'static [u16] {
    static CLS: OnceLock<Vec<u16>> = OnceLock::new();
    CLS.get_or_init(|| to_wide("Shell_TrayWnd"))
}

/// 获取主显示器物理边界、预留任务栏高度后的稳定底边（供 FixedBottom 模式使用，不受任务栏隐藏/弹出影响）、
/// 实时避让基准线（供 FollowTaskbar 模式使用），以及“自动隐藏任务栏当前是否已弹出”
pub fn primary_monitor_taskbar_metrics() -> (RECT, i32, i32, bool) {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let rc_mon = mi.rcMonitor;
        let work_bottom = mi.rcWork.bottom;
        let mut fixed_bottom = work_bottom;
        let mut safe_bottom = work_bottom;
        let auto_hide_enabled = is_taskbar_auto_hide_enabled();
        let mut taskbar_popped = false;

        if let Ok(tray_hwnd) = FindWindowW(PCWSTR(tray_class_wide().as_ptr()), PCWSTR::null()) {
            if !tray_hwnd.0.is_null() && IsWindowVisible(tray_hwnd).as_bool() {
                let tray_mon = MonitorFromWindow(tray_hwnd, MONITOR_DEFAULTTOPRIMARY);
                if tray_mon == mon {
                    let mut tr = RECT::default();
                    if GetWindowRect(tray_hwnd, &mut tr).is_ok() {
                        let tray_h = tr.bottom - tr.top;
                        let mon_h = rc_mon.bottom - rc_mon.top;
                        let exposed_h = rc_mon.bottom - tr.top;
                        if tray_h > 24 && tray_h < mon_h / 3 && tr.top > rc_mon.top + mon_h / 2 {
                            // 始终预留任务栏完整高度，避免自动隐藏任务栏弹出时覆盖 FixedBottom Dock
                            fixed_bottom = fixed_bottom.min(rc_mon.bottom - tray_h);
                            if exposed_h > 8 {
                                safe_bottom = safe_bottom.min(tr.top);
                                if auto_hide_enabled && exposed_h > 12 {
                                    taskbar_popped = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        (rc_mon, fixed_bottom, safe_bottom, taskbar_popped)
    }
}

thread_local! {
    static TASKBAR_AUTO_HIDE_CACHE: Cell<Option<(bool, Instant)>> = const { Cell::new(None) };
}

pub fn invalidate_taskbar_auto_hide_cache() {
    TASKBAR_AUTO_HIDE_CACHE.with(|c| c.set(None));
}

/// 通过官方 Shell API `SHAppBarMessage(ABM_GETSTATE)` 精确判定系统是否启用了“自动隐藏任务栏”，
/// 并缓存 2 秒（在设置/显示变化时立即失效），彻底消除任务栏滑出 60fps 动画期间向 Explorer 发同步 IPC 造成的卡顿。
pub fn is_taskbar_auto_hide_enabled() -> bool {
    if let Some((val, ts)) = TASKBAR_AUTO_HIDE_CACHE.with(|c| c.get()) {
        if ts.elapsed() < Duration::from_secs(2) {
            return val;
        }
    }
    let val = unsafe {
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            ..Default::default()
        };
        let state = SHAppBarMessage(ABM_GETSTATE, &mut abd);
        (state & (ABS_AUTOHIDE as usize)) != 0
    };
    TASKBAR_AUTO_HIDE_CACHE.with(|c| c.set(Some((val, Instant::now()))));
    val
}

pub fn primary_monitor_and_dock_bottom() -> (RECT, i32) {
    let (rc, _, bottom, _) = primary_monitor_taskbar_metrics();
    (rc, bottom)
}

/// 将常见 Win32 文件操作错误码翻译为可读中文提示
pub fn format_win32_file_error(code: Option<i32>, raw: &str) -> String {
    match code {
        Some(5) => "权限不足或目标为只读（错误 5）".to_string(),
        Some(17) => "跨磁盘卷无法直接重命名（错误 17）".to_string(),
        Some(32) | Some(33) => "文件正在被其他程序占用（错误 32）".to_string(),
        Some(80) | Some(183) => "目标位置已存在同名文件（错误 183）".to_string(),
        Some(112) => "目标磁盘空间不足（错误 112）".to_string(),
        Some(206) => "目标文件路径超过系统长度限制（错误 206）".to_string(),
        _ => raw.to_string(),
    }
}

/// 不覆盖式移动文件（同卷原子零拷贝；禁止跨盘，供同目录/同卷安全重命名使用）
pub fn move_file_no_overwrite(src: &Path, dst: &Path) -> Result<(), String> {
    let w_src = to_wide(&src.to_string_lossy());
    let w_dst = to_wide(&dst.to_string_lossy());
    unsafe {
        MoveFileExW(PCWSTR(w_src.as_ptr()), PCWSTR(w_dst.as_ptr()), MOVE_FILE_FLAGS(0)).map_err(
            |e| {
                let win32_code = (e.code().0 & 0xFFFF) as i32;
                format!(
                    "移动文件失败：{}",
                    format_win32_file_error(Some(win32_code), &format!("{:?}", e))
                )
            },
        )
    }
}

/// 支持跨磁盘卷的不覆盖式移动（先尝试同卷零拷贝；跨卷时使用 `MOVEFILE_COPY_ALLOWED` 且不设 `REPLACE_EXISTING`，绝不覆盖目标）
pub fn move_file_cross_volume_no_overwrite(src: &Path, dst: &Path) -> Result<(), String> {
    let w_src = to_wide(&src.to_string_lossy());
    let w_dst = to_wide(&dst.to_string_lossy());
    unsafe {
        match MoveFileExW(PCWSTR(w_src.as_ptr()), PCWSTR(w_dst.as_ptr()), MOVE_FILE_FLAGS(0)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let win32_code = (e.code().0 & 0xFFFF) as i32;
                // ERROR_NOT_SAME_DEVICE (17)：跨盘（如 C 盘桌面 -> D 盘映射目录），允许复制后删除且不覆盖已有目标
                if win32_code == 17 && !dst.exists() {
                    MoveFileExW(
                        PCWSTR(w_src.as_ptr()),
                        PCWSTR(w_dst.as_ptr()),
                        MOVEFILE_COPY_ALLOWED,
                    )
                    .map_err(|e2| {
                        let c2 = (e2.code().0 & 0xFFFF) as i32;
                        format!(
                            "跨盘移动文件失败：{}",
                            format_win32_file_error(Some(c2), &format!("{:?}", e2))
                        )
                    })
                } else {
                    Err(format!(
                        "移动文件失败：{}",
                        format_win32_file_error(Some(win32_code), &format!("{:?}", e))
                    ))
                }
            }
        }
    }
}

/// 为目标目录生成不重名路径；候选耗尽时返回 Err，绝不返回已存在路径导致静默覆盖
pub fn unique_dest_path(folder: &Path, file_name: &OsStr) -> Result<PathBuf, String> {
    unique_dest_path_with_limit(folder, file_name, 10_000)
}

pub fn unique_dest_path_with_limit(
    folder: &Path,
    file_name: &OsStr,
    max_attempts: usize,
) -> Result<PathBuf, String> {
    let candidate = folder.join(file_name);
    if !candidate.exists() {
        return Ok(candidate);
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for i in 1..=max_attempts {
        let next = if ext.is_empty() {
            format!("{} ({})", stem, i)
        } else {
            format!("{} ({}).{}", stem, i, ext)
        };
        let p = folder.join(next);
        if !p.exists() {
            return Ok(p);
        }
    }
    Err(format!(
        "目标目录中「{}」同名文件已达上限（{}），已中止操作以防止覆盖已有文件",
        file_name.to_string_lossy(),
        max_attempts
    ))
}

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "ClearDesk";
const LEGACY_RUN_VALUE_NAME: &str = "RustDeskShell";

unsafe fn query_run_value_string(hkey: HKEY, name: &str) -> Option<String> {
    let val_name = to_wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    if RegQueryValueExW(
        hkey,
        PCWSTR(val_name.as_ptr()),
        None,
        Some(&mut ty),
        None,
        Some(&mut size),
    )
    .is_err()
        || size == 0
        || size > 8192
        || (ty != REG_SZ && ty != REG_EXPAND_SZ)
    {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if RegQueryValueExW(
        hkey,
        PCWSTR(val_name.as_ptr()),
        None,
        Some(&mut ty),
        Some(buf.as_mut_ptr()),
        Some(&mut size),
    )
    .is_err()
    {
        return None;
    }
    buf.truncate(size as usize);
    let u16s: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(from_wide_slice(&u16s))
}

unsafe fn query_run_value_matches(hkey: HKEY, name: &str, expected: &str) -> bool {
    query_run_value_string(hkey, name).is_some_and(|stored| normalize_path(&stored) == expected)
}

/// 判定旧键名 `RustDeskShell` 的启动命令是否确属同一安装目录下的旧版 `rust-desk.exe`
pub(crate) fn is_legacy_same_dir_project_autostart(stored_cmd: &str, current_exe: &Path) -> bool {
    let trimmed = stored_cmd.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return false;
    }
    let stored_path = Path::new(trimmed);
    let is_legacy_name = stored_path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|f| f.eq_ignore_ascii_case("rust-desk.exe"));
    if !is_legacy_name {
        return false;
    }
    match (
        stored_path.parent().and_then(|p| p.to_str()),
        current_exe.parent().and_then(|p| p.to_str()),
    ) {
        (Some(sp), Some(cp)) => normalize_path(sp) == normalize_path(cp),
        _ => false,
    }
}

/// 探测是否残留指向同目录旧版 `rust-desk.exe` 的开机自启项（且新项尚未指向当前程序）
pub fn detect_legacy_autostart_target() -> Option<String> {
    let cur_exe = std::env::current_exe().ok()?;
    let expected = normalize_path(&cur_exe.to_string_lossy());
    unsafe {
        let subkey = to_wide(RUN_KEY_PATH);
        let mut hkey_raw = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey_raw,
        )
        .is_err()
        {
            return None;
        }
        let hkey = OwnedRegKey(hkey_raw);
        if query_run_value_matches(hkey.get(), RUN_VALUE_NAME, &expected) {
            return None;
        }
        let legacy = query_run_value_string(hkey.get(), LEGACY_RUN_VALUE_NAME)?;
        if is_legacy_same_dir_project_autostart(&legacy, &cur_exe) {
            Some(legacy)
        } else {
            None
        }
    }
}

/// 核验开机自启是否存在且实际指向当前 `current_exe()`（兼容旧注册表键名）
pub fn is_autostart_enabled() -> bool {
    let Ok(cur_exe) = std::env::current_exe() else {
        return false;
    };
    let expected = normalize_path(&cur_exe.to_string_lossy());
    unsafe {
        let subkey = to_wide(RUN_KEY_PATH);
        let mut hkey_raw = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey_raw,
        )
        .is_err()
        {
            return false;
        }
        let hkey = OwnedRegKey(hkey_raw);
        query_run_value_matches(hkey.get(), RUN_VALUE_NAME, &expected)
            || query_run_value_matches(hkey.get(), LEGACY_RUN_VALUE_NAME, &expected)
    }
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(RUN_KEY_PATH);
        let val_name = to_wide(RUN_VALUE_NAME);
        let legacy_name = to_wide(LEGACY_RUN_VALUE_NAME);
        let mut hkey_raw = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ | KEY_WRITE,
            &mut hkey_raw,
        )
        .ok()
        .map_err(|e| format!("打开注册表失败: {:?}", e))?;
        let hkey = OwnedRegKey(hkey_raw);

        let cur_exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let expected = normalize_path(&cur_exe.to_string_lossy());

        if enable {
            let cmd = format!("\"{}\"", cur_exe.display());
            let data_w = to_wide(&cmd);
            let bytes = std::slice::from_raw_parts(
                data_w.as_ptr() as *const u8,
                data_w.len() * std::mem::size_of::<u16>(),
            );
            // 先写入并回读核验新键，成功后再删除已核实属于本项目的旧键，避免写入失败把旧项一并丢掉
            RegSetValueExW(hkey.get(), PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("写入开机自启失败: {:?}", e))?;
            if !query_run_value_matches(hkey.get(), RUN_VALUE_NAME, &expected) {
                return Err("写入开机自启后回读核验失败，未移除旧项".to_string());
            }
            if let Some(legacy_cmd) = query_run_value_string(hkey.get(), LEGACY_RUN_VALUE_NAME) {
                if normalize_path(&legacy_cmd) == expected
                    || is_legacy_same_dir_project_autostart(&legacy_cmd, &cur_exe)
                {
                    let _ = RegDeleteValueW(hkey.get(), PCWSTR(legacy_name.as_ptr()));
                }
            }
            Ok(())
        } else {
            let del_new = RegDeleteValueW(hkey.get(), PCWSTR(val_name.as_ptr()));
            if del_new.is_err() && del_new != ERROR_FILE_NOT_FOUND {
                return Err(format!("删除开机自启项失败: {:?}", del_new));
            }
            if let Some(legacy_cmd) = query_run_value_string(hkey.get(), LEGACY_RUN_VALUE_NAME) {
                if normalize_path(&legacy_cmd) == expected
                    || is_legacy_same_dir_project_autostart(&legacy_cmd, &cur_exe)
                {
                    let del_old = RegDeleteValueW(hkey.get(), PCWSTR(legacy_name.as_ptr()));
                    if del_old.is_err() && del_old != ERROR_FILE_NOT_FOUND {
                        return Err(format!("删除旧版开机自启项失败: {:?}", del_old));
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_dest_path_errors_when_candidates_exhausted_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("rust_desk_u_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), b"original").unwrap();
        std::fs::write(dir.join("notes (1).txt"), b"1").unwrap();
        std::fs::write(dir.join("notes (2).txt"), b"2").unwrap();

        let err = unique_dest_path_with_limit(&dir, OsStr::new("notes.txt"), 2);
        assert!(err.is_err());
        assert_eq!(std::fs::read(dir.join("notes.txt")).unwrap(), b"original");

        let ok = unique_dest_path_with_limit(&dir, OsStr::new("notes.txt"), 3).unwrap();
        assert_eq!(ok, dir.join("notes (3).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_autostart_detection_matches_only_same_dir_legacy_exe() {
        let cur = Path::new(r"D:\Apps\ClearDesk\target\release\ClearDesk.exe");
        assert!(is_legacy_same_dir_project_autostart(
            r#""D:\Apps\ClearDesk\target\release\rust-desk.exe""#,
            cur
        ));
        assert!(is_legacy_same_dir_project_autostart(
            r"d:/apps/cleardesk/target/release/RUST-DESK.EXE",
            cur
        ));
        assert!(!is_legacy_same_dir_project_autostart(
            r#""C:\OtherDir\rust-desk.exe""#,
            cur
        ));
        assert!(!is_legacy_same_dir_project_autostart(
            r#""D:\Apps\ClearDesk\target\release\other.exe""#,
            cur
        ));
    }
}
