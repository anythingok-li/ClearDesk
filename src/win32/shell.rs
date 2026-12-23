use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};
use windows::Win32::UI::Shell::{
    DragQueryFileW, FOLDERID_PublicDesktop, FileOpenDialog, IFileOpenDialog, IShellItem,
    IShellLinkW, SHEmptyRecycleBinW, SHGetKnownFolderPath, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SHQueryRecycleBinW, SHQueryUserNotificationState, ShellExecuteExW,
    ShellLink, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, HDROP, KNOWN_FOLDER_FLAG,
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SEE_MASK_FLAG_NO_UI,
    SEE_MASK_NOASYNC, SEE_MASK_UNICODE, SHELLEXECUTEINFOW, SHQUERYRBINFO, SIGDN_FILESYSPATH,
    SLGP_RAWPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, FindWindowExW, FindWindowW, GetForegroundWindow,
    GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    IsZoomed, SendMessageTimeoutW, ASFW_ANY, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SMTO_ABORTIFHUNG,
    SW_SHOWNORMAL, WM_COMMAND, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_THICKFRAME,
};

use super::zorder::is_shell_overlay_class;
use super::{confirm_dialog, from_wide_slice, get_window_class, info_dialog, to_wide};
use crate::util::is_unc_path;
use crate::win32_raii::{catch_ffi, CoTaskMemPtr, ComStaGuard, OwnedRegKey};

/// `PKEY_AppUserModel_ID` ({9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 5)
pub const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};

/// 智能解码脚本字节（依次支持 UTF-16LE/BE BOM、UTF-8 与 Windows 本地 ANSI/GBK）
fn decode_script_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return from_wide_slice(&u16s);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return from_wide_slice(&u16s);
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.trim_start_matches('\u{FEFF}').to_string();
    }
    unsafe {
        let needed = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        if needed > 0 {
            let mut wide = vec![0u16; needed as usize];
            let written = MultiByteToWideChar(
                CP_ACP,
                MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
                bytes,
                Some(&mut wide),
            );
            if written > 0 {
                return from_wide_slice(&wide[..written as usize]);
            }
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// 从 .cmd / .bat / .vbs / .ps1 包装脚本中提取实际启动的目标 .exe 路径
pub fn extract_exe_from_script_text(script: &str) -> Option<String> {
    fn is_helper_tool(lower_name: &str) -> bool {
        matches!(
            lower_name,
            "cmd.exe"
                | "powershell.exe"
                | "pwsh.exe"
                | "conhost.exe"
                | "taskkill.exe"
                | "tasklist.exe"
                | "where.exe"
                | "findstr.exe"
                | "timeout.exe"
                | "ping.exe"
                | "reg.exe"
                | "netsh.exe"
                | "sc.exe"
                | "wscript.exe"
                | "cscript.exe"
                | "explorer.exe"
                | "rundll32.exe"
                | "msiexec.exe"
        )
    }

    let mut fallback: Option<String> = None;

    for raw_line in script.lines() {
        let line = raw_line.trim();
        let lower_line = line.to_ascii_lowercase();
        if line.is_empty()
            || lower_line.starts_with("rem ")
            || lower_line.starts_with("::")
            || lower_line.starts_with("echo ")
            || lower_line.starts_with("echo.")
            || lower_line.starts_with("set ")
            || lower_line.starts_with("@echo")
            || line.starts_with('#')
            || line.starts_with('\'')
        {
            continue;
        }

        let mut candidates: Vec<&str> = Vec::new();
        let mut in_quote = false;
        let mut q_start = 0usize;
        for (idx, ch) in line.char_indices() {
            if ch == '"' {
                if in_quote {
                    candidates.push(&line[q_start..idx]);
                    in_quote = false;
                } else {
                    in_quote = true;
                    q_start = idx + 1;
                }
            }
        }
        for tok in line.split_whitespace() {
            let trimmed = tok.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | ';' | ','));
            if !trimmed.is_empty() {
                candidates.push(trimmed);
            }
        }

        for cand in candidates {
            let clean = cand.trim().trim_matches('"').trim_matches('\'');
            let lower = clean.to_ascii_lowercase();
            if !lower.ends_with(".exe") {
                continue;
            }
            let fname = Path::new(clean)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if fname.is_empty() || is_helper_tool(&fname) {
                continue;
            }
            if Path::new(clean).is_file() {
                return Some(clean.to_string());
            }
            if fallback.is_none() && (clean.contains('\\') || clean.contains('/')) {
                fallback = Some(clean.to_string());
            }
        }
    }

    fallback
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedExeOrigin {
    /// 直接指向 .exe，或通过 .lnk 快捷方式明确指向 .exe（可作为精确关闭/强杀依据）
    DirectOrShortcut,
    /// 通过解析 .cmd/.bat/.vbs/.ps1/.wsf 脚本文本启发式提取（仅用于展示与切换，禁止用于关闭/强杀）
    ScriptHeuristic,
    /// 非 .exe 目标（脚本本体、文档、文件夹、URI 等）
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExeInfo {
    pub path: String,
    pub origin: ResolvedExeOrigin,
}

/// 解析快捷方式（.lnk）及包装脚本背后运行的目标路径，同时保留解析来源
pub fn resolve_effective_exe_with_origin(path: &str) -> Option<ResolvedExeInfo> {
    let resolved = resolve_lnk_target(path).unwrap_or_else(|| path.to_string());
    if resolved.is_empty() {
        return None;
    }
    let ext = Path::new(&resolved)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ext == "exe" {
        return Some(ResolvedExeInfo {
            path: resolved,
            origin: ResolvedExeOrigin::DirectOrShortcut,
        });
    }

    if matches!(ext.as_str(), "cmd" | "bat" | "vbs" | "ps1" | "wsf") {
        if let Ok(file) = File::open(&resolved) {
            let mut bytes = Vec::with_capacity(4096);
            if file.take(32 * 1024).read_to_end(&mut bytes).is_ok() {
                let text = decode_script_bytes(&bytes);
                if let Some(exe) = extract_exe_from_script_text(&text) {
                    return Some(ResolvedExeInfo {
                        path: exe,
                        origin: ResolvedExeOrigin::ScriptHeuristic,
                    });
                }
            }
        }
    }

    Some(ResolvedExeInfo {
        path: resolved,
        origin: ResolvedExeOrigin::Other,
    })
}

/// 仅返回已核实的直接 .exe 或 .lnk 直接指向的 .exe，绝不采信脚本内容启发式提取结果
pub fn resolve_verified_direct_exe(path: &str) -> Option<String> {
    let info = resolve_effective_exe_with_origin(path)?;
    if info.origin == ResolvedExeOrigin::DirectOrShortcut {
        Some(info.path)
    } else {
        None
    }
}

/// 解析快捷方式（.lnk）及包装脚本背后真正运行的 .exe 路径（脚本限制最大读取 32 KB，避免大文件撑爆内存）
pub fn resolve_effective_exe(path: &str) -> Option<String> {
    resolve_effective_exe_with_origin(path).map(|i| i.path)
}

pub fn is_generic_shared_dir(dir_norm_lower: &str) -> bool {
    let trimmed = dir_norm_lower.trim_end_matches('\\');
    if trimmed.is_empty() || trimmed.len() <= 3 {
        return true;
    }
    let endings = [
        "\\windows",
        "\\windows\\system32",
        "\\windows\\syswow64",
        "\\program files",
        "\\program files (x86)",
        "\\desktop",
        "\\downloads",
        "\\programs",
        "\\windowsapps",
    ];
    endings.iter().any(|e| trimmed.ends_with(e))
}

pub fn resolve_lnk_target(path: &str) -> Option<String> {
    if !path.to_lowercase().ends_with(".lnk") {
        return Some(path.to_string());
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        let wide = to_wide(path);
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 2048];
        // 使用 SLGP_RAWPATH 避免离线 UNC/移动盘快捷方式触发同步分布式链接追踪冻结主线程
        link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
        let resolved = from_wide_slice(&buf);
        if resolved.is_empty() {
            None
        } else {
            Some(resolved)
        }
    }
}

/// 解析 `.lnk` 快捷方式内嵌的 `AppUserModelId`（用于匹配 UWP/Store、Electron、Chrome/Edge PWA）
pub fn resolve_lnk_aumid(path: &str) -> Option<String> {
    if !path.to_lowercase().ends_with(".lnk") {
        return None;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        let wide = to_wide(path);
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let store: IPropertyStore = link.cast().ok()?;
        let pv = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let s = pv.to_string();
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// 判断路径是否为适合「以管理员身份运行 (runas)」的本地可执行文件或快捷方式（排除 shell:、UNC 网络路径与普通目录）
pub fn supports_run_as_admin(target: &str) -> bool {
    let trimmed = target.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.to_ascii_lowercase().starts_with("shell:")
        || is_unc_path(trimmed)
    {
        return false;
    }
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "exe" | "lnk" | "cmd" | "bat" | "ps1" | "msi" | "msc" | "com"
    )
}

fn normalize_dir_for_explorer(path: &str) -> String {
    let mut s = path.trim().trim_matches('"').replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

fn should_open_dir_via_explorer(target: &str, args: &str, is_dir: bool) -> bool {
    let trimmed = target.trim().trim_matches('"');
    is_dir
        && args.trim().is_empty()
        && !trimmed.is_empty()
        && !is_unc_path(trimmed)
        && !trimmed.to_ascii_lowercase().starts_with("shell:")
        && !trimmed.contains(',')
        && !trimmed.contains('"')
}

fn system_explorer_exe() -> PathBuf {
    if let Some(windir) = std::env::var_os("WINDIR") {
        let p = PathBuf::from(windir).join("explorer.exe");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(r"C:\Windows\explorer.exe")
}

/// 通过绝对路径直接启动 `explorer.exe` 打开本地目录，绕开无消息泵 STA 线程调用
/// `ShellExecuteW` 时可能发生的 COM/DDE 阻塞与线程永久泄漏。
fn open_local_dir_via_explorer(path: &str) -> Result<(), String> {
    let normalized = normalize_dir_for_explorer(path);
    let explorer = system_explorer_exe();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    Command::new(&explorer)
        .arg(&normalized)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动资源管理器（{}）：{}", explorer.display(), e))
}

fn is_shell_cancelled_error(err: &windows::core::Error) -> bool {
    let code = err.code().0 as u32;
    code == 0x8007_04C7 || code == 1223
}

fn shell_execute_verb(target: &str, args: &str, verb_str: &'static str) {
    let target_owned = target.to_string();
    let args_owned = args.to_string();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    std::thread::spawn(move || {
        let _com = ComStaGuard::init();
        let verb = to_wide(verb_str);
        let file = to_wide(&target_owned);
        let params = to_wide(&args_owned);
        let lower_target = target_owned.to_ascii_lowercase();
        // 对 .lnk / .url / shell: 传 null lpDirectory，保留快捷方式自身配置的 WorkingDirectory 不被桌面目录覆盖
        let preserve_shortcut_cwd = lower_target.ends_with(".lnk")
            || lower_target.ends_with(".url")
            || lower_target.starts_with("shell:");
        let dir = if preserve_shortcut_cwd {
            vec![0]
        } else {
            Path::new(&target_owned)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| to_wide(&p.to_string_lossy()))
                .unwrap_or_else(|| vec![0])
        };

        let mut fmask = SEE_MASK_UNICODE | SEE_MASK_NOASYNC;
        if verb_str != "runas" {
            fmask |= SEE_MASK_FLAG_NO_UI;
        }

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: fmask,
            hwnd: HWND::default(),
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: if args_owned.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(params.as_ptr())
            },
            lpDirectory: if dir.len() > 1 {
                PCWSTR(dir.as_ptr())
            } else {
                PCWSTR::null()
            },
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };

        let res = unsafe { ShellExecuteExW(&mut sei) };
        if let Err(err) = res {
            if !(verb_str == "runas" && is_shell_cancelled_error(&err)) {
                info_dialog(
                    HWND::default(),
                    "打开失败",
                    &format!("无法打开目标：\n{}\n\n{}", target_owned, err.message()),
                );
            }
        }
    });
}

pub fn shell_open(target: &str, args: &str) {
    let trimmed = target.trim().trim_matches('"');
    if !trimmed.is_empty() && should_open_dir_via_explorer(trimmed, args, Path::new(trimmed).is_dir())
    {
        if let Err(err) = open_local_dir_via_explorer(trimmed) {
            info_dialog(
                HWND::default(),
                "打开文件夹失败",
                &format!("无法打开文件夹：\n{}\n\n{}", trimmed, err),
            );
        }
        return;
    }
    shell_execute_verb(target, args, "open");
}

/// 异步触发 Windows UAC 提权启动（对 UNC 路径与非空隐藏参数强制弹窗明示，杜绝静默提权风险）
pub fn shell_open_as_admin(owner: HWND, target: &str, args: &str) {
    let trimmed = target.trim().trim_matches('"');
    if is_unc_path(trimmed) {
        let ok = confirm_dialog(
            owner,
            "远程路径提权确认",
            &format!(
                "目标位于网络共享路径（UNC），以管理员身份运行存在安全风险。\n\n目标：{}\n\n确定继续吗？",
                trimmed
            ),
        );
        if !ok {
            return;
        }
    } else if !args.trim().is_empty() {
        let ok = confirm_dialog(
            owner,
            "确认管理员运行参数",
            &format!(
                "即将以管理员身份启动以下程序及附加参数：\n\n程序：{}\n参数：{}\n\n确定继续吗？",
                trimmed, args
            ),
        );
        if !ok {
            return;
        }
    }
    shell_execute_verb(target, args, "runas");
}

/// 使用原生 Shell API `SHParseDisplayName` + `SHOpenFolderAndSelectItems` 在资源管理器中定位文件，
/// 彻底消除命令行引号拼接注入风险，且复用已有资源管理器窗口。
pub fn open_in_explorer_select(target: &str) {
    let target_owned = target.to_string();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    std::thread::spawn(move || {
        let _com = ComStaGuard::init();
        let wide = to_wide(&target_owned);
        unsafe {
            let mut pidl_raw: *mut ITEMIDLIST = std::ptr::null_mut();
            if SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl_raw, 0, None).is_ok()
                && !pidl_raw.is_null()
            {
                let pidl = CoTaskMemPtr(pidl_raw);
                let _ = SHOpenFolderAndSelectItems(pidl.0, None, 0);
            } else if let Some(parent) = Path::new(&target_owned).parent() {
                if parent.is_dir() {
                    let p_str = parent.to_string_lossy();
                    if should_open_dir_via_explorer(&p_str, "", true) {
                        if let Err(err) = open_local_dir_via_explorer(&p_str) {
                            info_dialog(
                                HWND::default(),
                                "打开文件夹失败",
                                &format!("无法打开文件夹：\n{}\n\n{}", p_str, err),
                            );
                        }
                    } else {
                        shell_execute_verb(&p_str, "", "open");
                    }
                }
            }
        }
    });
}

pub fn extract_dropped_files(hdrop: HDROP) -> Vec<String> {
    let mut files = Vec::new();
    unsafe {
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            if len > 0 {
                let alloc = (len as usize).saturating_add(1);
                let mut buf = vec![0u16; alloc];
                let written = (DragQueryFileW(hdrop, i, Some(&mut buf)) as usize).min(buf.len());
                let s = from_wide_slice(&buf[..written]);
                if !s.is_empty() {
                    files.push(s);
                }
            }
        }
    }
    files
}

pub fn pick_folder_dialog(owner: HWND, title: &str) -> Option<String> {
    pick_shell_dialog(owner, title, true)
}

pub fn pick_file_dialog(owner: HWND, title: &str) -> Option<String> {
    pick_shell_dialog(owner, title, false)
}

fn pick_shell_dialog(owner: HWND, title: &str, folders_only: bool) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut opts = dialog.GetOptions().ok()?;
        opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST;
        if folders_only {
            opts |= FOS_PICKFOLDERS;
        }
        dialog.SetOptions(opts).ok()?;
        let title_w = to_wide(title);
        let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
        dialog.Show(owner).ok()?;
        let item: IShellItem = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let _guard = CoTaskMemPtr(pwstr.0);
        pwstr.to_string().ok()
    }
}

fn cached_progman_wide() -> &'static [u16] {
    static W: OnceLock<Vec<u16>> = OnceLock::new();
    W.get_or_init(|| to_wide("Progman"))
}

fn cached_defview_wide() -> &'static [u16] {
    static W: OnceLock<Vec<u16>> = OnceLock::new();
    W.get_or_init(|| to_wide("SHELLDLL_DefView"))
}

fn cached_listview_wide() -> &'static [u16] {
    static W: OnceLock<Vec<u16>> = OnceLock::new();
    W.get_or_init(|| to_wide("SysListView32"))
}

fn find_all_shell_defviews() -> Vec<HWND> {
    let mut views = Vec::new();
    unsafe {
        let progman_w = cached_progman_wide();
        let defview_w = cached_defview_wide();
        if let Ok(progman) = FindWindowW(PCWSTR(progman_w.as_ptr()), PCWSTR::null()) {
            if !progman.0.is_null() {
                if let Ok(dv) = FindWindowExW(
                    progman,
                    HWND::default(),
                    PCWSTR(defview_w.as_ptr()),
                    PCWSTR::null(),
                ) {
                    if !dv.0.is_null() {
                        views.push(dv);
                    }
                }
            }
        }

        struct SearchCtx {
            defview_w: &'static [u16],
            views: Vec<HWND>,
        }
        let mut ctx = SearchCtx { defview_w, views };
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            catch_ffi(BOOL(1), || {
                let ctx = &mut *(lparam.0 as *mut SearchCtx);
                if let Ok(dv) = FindWindowExW(
                    hwnd,
                    HWND::default(),
                    PCWSTR(ctx.defview_w.as_ptr()),
                    PCWSTR::null(),
                ) {
                    if !dv.0.is_null() && !ctx.views.contains(&dv) {
                        ctx.views.push(dv);
                    }
                }
                BOOL(1)
            })
        }
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut SearchCtx as isize));
        ctx.views
    }
}

fn defview_listview_visible(defview: HWND) -> Option<bool> {
    unsafe {
        let lv_w = cached_listview_wide();
        let lv = FindWindowExW(
            defview,
            HWND::default(),
            PCWSTR(lv_w.as_ptr()),
            PCWSTR::null(),
        )
        .ok()?;
        (!lv.0.is_null()).then(|| IsWindowVisible(lv).as_bool())
    }
}

pub fn is_desktop_icons_visible() -> bool {
    let views = find_all_shell_defviews();
    if views.is_empty() {
        return true;
    }
    let mut found_any_lv = false;
    for dv in views {
        if let Some(vis) = defview_listview_visible(dv) {
            found_any_lv = true;
            if vis {
                return true;
            }
        }
    }
    !found_any_lv
}

/// 等价于桌面右键 -> 查看 -> 显示桌面图标（使用 `SendMessageTimeoutW` 防 Explorer 挂起锁死 UI）。
/// 返回是否已复核达到目标显隐状态，杜绝在 Win11 24H2+/动态壁纸/权限不一致时静默失败。
pub fn set_desktop_icons_visible(show: bool) -> bool {
    set_desktop_icons_visible_inner(show, 500, true)
}

/// 崩溃钩子专用快速恢复（超时缩短至 150ms 且不睡眠等待，避免阻塞异常报告）
pub fn set_desktop_icons_visible_fast(show: bool) -> bool {
    set_desktop_icons_visible_inner(show, 150, false)
}

/// 正常退出专用：带重试地恢复 Windows 原生桌面图标（不触发多余 Z-Order 重排）
pub fn restore_desktop_icons_with_retry(attempts: u32) -> bool {
    let max_tries = attempts.max(1);
    for i in 0..max_tries {
        if set_desktop_icons_visible_inner(true, 800, true) {
            return true;
        }
        if i + 1 < max_tries {
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
    }
    is_desktop_icons_visible()
}

/// 查询系统回收站当前项目总数（失败时按空处理）
pub fn query_recycle_bin_item_count() -> u64 {
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    let ok = unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() };
    if ok {
        info.i64NumItems.max(0) as u64
    } else {
        0
    }
}

/// 调用系统原生对话框清空回收站（保留确认提示、进度与音效）
pub fn empty_recycle_bin(owner: HWND) -> bool {
    unsafe { SHEmptyRecycleBinW(owner, PCWSTR::null(), 0).is_ok() }
}

fn set_desktop_icons_visible_inner(show: bool, timeout_ms: u32, verify_retry: bool) -> bool {
    let views = find_all_shell_defviews();
    if views.is_empty() {
        return false;
    }
    if is_desktop_icons_visible() == show {
        return true;
    }
    for dv in views {
        if defview_listview_visible(dv) == Some(show) {
            continue;
        }
        unsafe {
            let mut result = 0usize;
            let _ = SendMessageTimeoutW(
                dv,
                WM_COMMAND,
                WPARAM(0x7402),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                timeout_ms,
                Some(&mut result),
            );
        }
    }
    if is_desktop_icons_visible() == show {
        return true;
    }
    if verify_retry {
        std::thread::sleep(std::time::Duration::from_millis(60));
        return is_desktop_icons_visible() == show;
    }
    false
}

/// 解析 `...\WindowsApps\<Name>_<Version>_<Arch>_<Res>_<PublisherId>\<RelExe>` 路径：
/// 返回 `(package_name, publisher_id, rel_exe)`（忽略大小写识别 `WindowsApps` 目录）。
pub(crate) fn parse_windowsapps_path(path: &str) -> Option<(String, String, String)> {
    let unified = path.trim().trim_matches('"').replace('/', "\\");
    let lower = unified.to_ascii_lowercase();
    let marker = "\\windowsapps\\";
    let pos = lower.find(marker)?;
    let rest = &unified[pos + marker.len()..];
    let sep = rest.find('\\')?;
    let pkg_full = &rest[..sep];
    let rel_exe = rest[sep + 1..].trim_start_matches('\\');
    if pkg_full.is_empty() || rel_exe.is_empty() {
        return None;
    }
    let first_us = pkg_full.find('_')?;
    let last_us = pkg_full.rfind('_')?;
    if first_us >= last_us {
        return None;
    }
    let pkg_name = &pkg_full[..first_us];
    let publisher_id = &pkg_full[last_us + 1..];
    if pkg_name.is_empty() || publisher_id.len() < 8 {
        return None;
    }
    Some((
        pkg_name.to_string(),
        publisher_id.to_string(),
        rel_exe.to_string(),
    ))
}

fn parse_xml_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", attr_name.to_ascii_lowercase());
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find(&needle) {
        let abs = offset + pos;
        let boundary_ok = abs == 0
            || tag.as_bytes()[abs - 1].is_ascii_whitespace()
            || tag.as_bytes()[abs - 1] == b'<';
        if boundary_ok {
            let after = tag[abs + needle.len()..].trim_start();
            let quote = after.as_bytes().first().copied()?;
            if quote == b'"' || quote == b'\'' {
                let inner = &after[1..];
                let end = inner.find(quote as char)?;
                return Some(inner[..end].to_string());
            }
        }
        offset = abs + needle.len();
    }
    None
}

/// 轻量解析 `AppxManifest.xml` 中全部 `<Application Id="..." Executable="...">` 条目
pub(crate) fn parse_appx_manifest_applications(xml: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let lower = xml.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("<application") {
        let start = cursor + rel;
        let after_kw = start + "<application".len();
        let next_b = xml.as_bytes().get(after_kw).copied().unwrap_or(0);
        if next_b.is_ascii_whitespace() || next_b == b'>' || next_b == b'/' {
            if let Some(end_rel) = xml[after_kw..].find('>') {
                let tag = &xml[start..after_kw + end_rel + 1];
                if let Some(id) = parse_xml_attr(tag, "Id") {
                    let exe = parse_xml_attr(tag, "Executable");
                    out.push((id, exe));
                }
                cursor = after_kw + end_rel + 1;
                continue;
            }
        }
        cursor = after_kw;
    }
    out
}

fn parse_pkg_version_tuple(pkg_full: &str) -> (u64, u64, u64, u64) {
    let mut parts = pkg_full.split('_');
    let _name = parts.next();
    let ver = parts.next().unwrap_or("");
    let mut nums = ver.split('.').map(|s| s.parse::<u64>().unwrap_or(0));
    (
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
    )
}

unsafe fn query_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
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
    let s = from_wide_slice(&u16s);
    (!s.is_empty()).then_some(s)
}

const APPMODEL_PACKAGES_REG: &str =
    r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";

/// 查询当前用户已安装的指定 `PackageFamilyName`（`pkg_name` + `publisher_id`）最新版本的 `PackageRootFolder`
fn find_installed_package_root_by_family(pkg_name: &str, publisher_id: &str) -> Option<PathBuf> {
    let subkey = to_wide(APPMODEL_PACKAGES_REG);
    let mut root_key = HKEY::default();
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut root_key,
        )
        .is_err()
        {
            return None;
        }
    }
    let _root_guard = OwnedRegKey(root_key);

    let prefix_lower = format!("{}_", pkg_name.to_ascii_lowercase());
    let suffix_lower = format!("_{}", publisher_id.to_ascii_lowercase());

    let mut best: Option<((u64, u64, u64, u64), PathBuf)> = None;
    let mut idx = 0u32;
    let mut name_buf = vec![0u16; 512];
    loop {
        let mut name_len = name_buf.len() as u32;
        let res = unsafe {
            RegEnumKeyExW(
                root_key,
                idx,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                windows::core::PWSTR::null(),
                None,
                None,
            )
        };
        if res.is_err() {
            break;
        }
        idx += 1;
        let sub_name = from_wide_slice(&name_buf[..(name_len as usize).min(name_buf.len())]);
        let lower = sub_name.to_ascii_lowercase();
        if !lower.starts_with(&prefix_lower) || !lower.ends_with(&suffix_lower) {
            continue;
        }
        let sub_w = to_wide(&sub_name);
        let mut pkg_key = HKEY::default();
        if unsafe { RegOpenKeyExW(root_key, PCWSTR(sub_w.as_ptr()), 0, KEY_READ, &mut pkg_key) }
            .is_ok()
        {
            let _pkg_guard = OwnedRegKey(pkg_key);
            if let Some(folder) = unsafe { query_reg_sz(pkg_key, "PackageRootFolder") } {
                let p = PathBuf::from(&folder);
                if p.is_dir() {
                    let ver = parse_pkg_version_tuple(&sub_name);
                    if best.as_ref().is_none_or(|(bv, _)| ver > *bv) {
                        best = Some((ver, p));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// 将任意新/旧版本的 `C:\Program Files\WindowsApps\<PkgFullName>\<RelExe>` 自动解析为：
/// - 版本无关的 `AUMID`（如 `Microsoft.WindowsTerminal_8wekyb3d8bbwe!App`）
/// - 当前已安装最新版本的真实 `.exe` 物理路径（若存在）
pub fn resolve_windowsapps_aumid_and_exe(path: &str) -> Option<(String, Option<String>)> {
    let (pkg_name, publisher_id, rel_exe) = parse_windowsapps_path(path)?;
    let root = find_installed_package_root_by_family(&pkg_name, &publisher_id)?;
    let manifest_path = root.join("AppxManifest.xml");
    let xml = std::fs::read_to_string(&manifest_path).ok()?;
    let apps = parse_appx_manifest_applications(&xml);
    if apps.is_empty() {
        return None;
    }

    let rel_norm = rel_exe.replace('/', "\\").to_ascii_lowercase();
    let rel_fname = Path::new(&rel_norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    let matched = apps
        .iter()
        .find(|(_, exe)| {
            exe.as_deref()
                .map(|e| e.replace('/', "\\").to_ascii_lowercase() == rel_norm)
                .unwrap_or(false)
        })
        .or_else(|| {
            apps.iter().find(|(_, exe)| {
                exe.as_deref()
                    .and_then(|e| {
                        Path::new(&e.replace('/', "\\"))
                            .file_name()
                            .and_then(|f| f.to_str())
                            .map(|f| f.to_ascii_lowercase() == rel_fname)
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(&apps[0]);

    let aumid = format!("{}_{}!{}", pkg_name, publisher_id, matched.0);
    let latest_exe = matched
        .1
        .as_deref()
        .map(|e| root.join(e.replace('/', "\\")))
        .filter(|p| p.is_file())
        .or_else(|| {
            let direct = root.join(&rel_exe);
            direct.is_file().then_some(direct)
        })
        .map(|p| p.to_string_lossy().to_string());

    Some((aumid, latest_exe))
}

/// 从 `AUMID`（`PackageFamilyName!AppId`）反查当前已安装最新版本的物理 `.exe` 路径（用于图标兜底与进程匹配）
pub fn resolve_aumid_to_installed_exe(aumid: &str) -> Option<String> {
    let trimmed = aumid.trim();
    let bang = trimmed.find('!')?;
    let family = &trimmed[..bang];
    let app_id = &trimmed[bang + 1..];
    let us = family.rfind('_')?;
    let pkg_name = &family[..us];
    let publisher_id = &family[us + 1..];
    if pkg_name.is_empty() || publisher_id.is_empty() || app_id.is_empty() {
        return None;
    }
    let root = find_installed_package_root_by_family(pkg_name, publisher_id)?;
    let xml = std::fs::read_to_string(root.join("AppxManifest.xml")).ok()?;
    let apps = parse_appx_manifest_applications(&xml);
    let picked = apps
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(app_id))
        .or_else(|| apps.first())?;
    let exe_rel = picked.1.as_deref()?;
    let full = root.join(exe_rel.replace('/', "\\"));
    full.is_file().then(|| full.to_string_lossy().to_string())
}

fn is_window_fullscreen_on_primary_monitor(
    hwnd: HWND,
    self_pid: u32,
    primary_mon: HMONITOR,
    mon: RECT,
    rc_work: RECT,
) -> bool {
    unsafe {
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == self_pid {
            return false;
        }
        let cls = get_window_class(hwnd);
        if is_shell_overlay_class(&cls) {
            return false;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) != primary_mon {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let covers_screen = r.left <= mon.left + 2
            && r.top <= mon.top + 2
            && r.right >= mon.right - 2
            && r.bottom >= mon.bottom - 2;
        if !covers_screen {
            return false;
        }
        let work_is_smaller = (mon.bottom - rc_work.bottom) > 4
            || (rc_work.top - mon.top) > 4
            || (rc_work.left - mon.left) > 4
            || (mon.right - rc_work.right) > 4;
        if work_is_smaller {
            // 常驻任务栏存在时，任何压过任务栏铺满整个 rcMonitor 的窗口均是全屏
            return true;
        }
        // 自动隐藏任务栏开启时 rcWork == rcMonitor：
        // 普通最大化窗口同时满足 IsZoomed + WS_CAPTION + WS_THICKFRAME；
        // 浏览器 F11 / HTML5 视频全屏 / 无边框全屏游戏均不满足该三元组。
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let has_thickframe = (style & WS_THICKFRAME.0) == WS_THICKFRAME.0;
        let is_zoomed = IsZoomed(hwnd).as_bool();
        !(is_zoomed && has_caption && has_thickframe)
    }
}

/// 当任务栏等系统浮层短暂激活（如全屏下鼠标划到底部呼出自动隐藏任务栏）时，
/// 沿 Z-Order 向下寻找位于其正下方的首个真实可见应用窗口，避免误判为退出全屏。
fn find_top_real_app_window_on_primary_monitor(self_pid: u32, primary_mon: HMONITOR) -> Option<HWND> {
    struct Ctx {
        self_pid: u32,
        primary_mon: HMONITOR,
        found: Option<HWND>,
    }
    let mut ctx = Ctx {
        self_pid,
        primary_mon,
        found: None,
    };
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            let cls = get_window_class(hwnd);
            if cls == "Progman" || cls == "WorkerW" {
                // 已经扫到桌面壁纸层，说明上方没有任何真实应用窗口
                return BOOL(0);
            }
            if is_shell_overlay_class(&cls) {
                return BOOL(1);
            }
            // 跳过 TOPMOST 悬浮挂件、穿透层、工具提示与浏览器全屏退出气泡等非主应用窗口
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOPMOST.0) != 0 || (ex & WS_EX_TRANSPARENT.0) != 0 {
                return BOOL(1);
            }
            let is_app = (ex & WS_EX_APPWINDOW.0) != 0;
            if ((ex & WS_EX_TOOLWINDOW.0) != 0 || (ex & WS_EX_NOACTIVATE.0) != 0) && !is_app {
                return BOOL(1);
            }
            if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                if !owner.0.is_null() && !is_app {
                    return BOOL(1);
                }
            }
            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return BOOL(1);
            }
            if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) != ctx.primary_mon {
                return BOOL(1);
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err()
                || (r.right - r.left) < 120
                || (r.bottom - r.top) < 80
            {
                return BOOL(1);
            }
            ctx.found = Some(hwnd);
            BOOL(0)
        })
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

/// 综合检测主显示器上是否存在独占全屏、无边框全屏游戏或全屏浏览器/视频应用：
/// 1. `SHQueryUserNotificationState()` 命中 D3D 独占全屏 / 演示模式；
/// 2. 主屏前台可见应用窗口完整覆盖整个 `rcMonitor`；
/// 3. 若鼠标划到底部呼出自动隐藏任务栏导致 `Shell_TrayWnd` 等系统浮层短暂置前，
///    向下检查其正下方的顶层真实应用窗口是否仍处于全屏（桌面壁纸层 `Progman`/`WorkerW` 除外）。
pub fn is_fullscreen_app_on_primary_monitor(self_pid: u32) -> bool {
    unsafe {
        let primary_mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(primary_mon, &mut mi).as_bool() {
            return false;
        }
        let mon = mi.rcMonitor;
        let rc_work = mi.rcWork;

        if let Ok(state) = SHQueryUserNotificationState() {
            if matches!(
                state,
                QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE
            ) {
                return true;
            }
            if state == QUNS_BUSY {
                let fg = GetForegroundWindow();
                if is_window_fullscreen_on_primary_monitor(fg, self_pid, primary_mon, mon, rc_work)
                {
                    return true;
                }
            }
        }

        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let cls = get_window_class(fg);
            // 若用户已切回桌面壁纸层（如 Win+D），明确不是全屏状态
            if cls == "Progman" || cls == "WorkerW" {
                return false;
            }
            if !is_shell_overlay_class(&cls) {
                return is_window_fullscreen_on_primary_monitor(
                    fg,
                    self_pid,
                    primary_mon,
                    mon,
                    rc_work,
                );
            }
            // 前台为 Shell_TrayWnd / 系统浮层（如全屏浏览器下划出自动隐藏任务栏）：
            // 检查正下方顶层真实应用窗口是否仍在全屏，避免误判退出全屏导致 Dock 弹起卡顿
            if let Some(under_app) =
                find_top_real_app_window_on_primary_monitor(self_pid, primary_mon)
            {
                return is_window_fullscreen_on_primary_monitor(
                    under_app,
                    self_pid,
                    primary_mon,
                    mon,
                    rc_work,
                );
            }
            return false;
        }
        false
    }
}

/// 检测当前是否处于全屏游戏 / 视频独占 / 演示模式，用于挂起非必要时钟与后台渲染
pub fn is_fullscreen_exclusive_active() -> bool {
    is_fullscreen_app_on_primary_monitor(std::process::id())
}

pub fn known_public_desktop_dir() -> Option<PathBuf> {
    unsafe {
        let pwstr =
            SHGetKnownFolderPath(&FOLDERID_PublicDesktop, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let _guard = CoTaskMemPtr(pwstr.0);
        pwstr.to_string().ok().filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_exe_from_script_parses_proxy_cmd() {
        let script = r#"
@echo off
rem Sample proxy launcher.
set "HTTP_PROXY=http://127.0.0.1:7890"
cmd.exe /c echo ok
echo fake C:\bad\not_launched.exe
start "SampleApp" "C:\Users\demo\AppData\Local\Programs\SampleApp\SampleApp.exe" %*
"#;
        let extracted = extract_exe_from_script_text(script).unwrap();
        assert_eq!(
            extracted.to_ascii_lowercase(),
            r"c:\users\demo\appdata\local\programs\sampleapp\sampleapp.exe"
        );
    }

    #[test]
    fn generic_shared_dirs_are_excluded_from_fuzzy_launcher_match() {
        assert!(is_generic_shared_dir(r"c:\windows\system32"));
        assert!(is_generic_shared_dir(r"c:\windows"));
        assert!(is_generic_shared_dir(r"c:\program files"));
        assert!(!is_generic_shared_dir(r"c:\program files\pdfgear"));
    }

    #[test]
    fn should_open_dir_via_explorer_filters_special_paths() {
        assert!(should_open_dir_via_explorer(
            r"C:\Users\demo\Desktop\项目",
            "",
            true
        ));
        assert!(!should_open_dir_via_explorer(
            r"C:\Users\demo\Desktop\note.txt",
            "",
            false
        ));
        assert!(!should_open_dir_via_explorer(
            r"C:\Users\demo\Desktop\项目",
            "--arg",
            true
        ));
        assert!(!should_open_dir_via_explorer(
            r"\\server\share\dir",
            "",
            true
        ));
        assert!(!should_open_dir_via_explorer(
            r"shell:AppsFolder\Demo!App",
            "",
            true
        ));
        assert!(!should_open_dir_via_explorer(r"D:\a,b", "", true));
    }

    #[test]
    fn normalize_dir_for_explorer_keeps_drive_root_and_trims_trailing_slash() {
        assert_eq!(normalize_dir_for_explorer(r"C:\"), r"C:\");
        assert_eq!(normalize_dir_for_explorer("C:/"), r"C:\");
        assert_eq!(
            normalize_dir_for_explorer(r"D:\Work\SubDir\\\"),
            r"D:\Work\SubDir"
        );
        assert_eq!(
            normalize_dir_for_explorer(r#""D:/Work/My Dir/""#),
            r"D:\Work\My Dir"
        );
    }

    #[test]
    fn supports_run_as_admin_filters_executables_and_excludes_uwp_unc_and_docs() {
        assert!(supports_run_as_admin(r"C:\Windows\System32\cmd.exe"));
        assert!(supports_run_as_admin(r"C:\Users\demo\Desktop\SampleApp.lnk"));
        assert!(supports_run_as_admin(r"D:\Scripts\launch.cmd"));
        assert!(supports_run_as_admin(r"D:\Tools\setup.msi"));
        assert!(!supports_run_as_admin(
            r"shell:AppsFolder\OpenAI.Codex_2p2nqsd0c76g0!App"
        ));
        assert!(!supports_run_as_admin(r"\\server\share\tool.exe"));
        assert!(!supports_run_as_admin(r"D:\Notes\readme.txt"));
        assert!(!supports_run_as_admin(r"D:\Projects\ClearDesk"));
    }

    #[test]
    fn windowsapps_path_and_manifest_parser_extract_family_and_matching_app_id() {
        let parsed = parse_windowsapps_path(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.25.3131.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe",
        )
        .expect("应成功解析 WindowsApps 路径");
        assert_eq!(parsed.0, "Microsoft.WindowsTerminal");
        assert_eq!(parsed.1, "8wekyb3d8bbwe");
        assert_eq!(parsed.2, "WindowsTerminal.exe");

        let parsed_codex = parse_windowsapps_path(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.5372.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe",
        )
        .expect("应成功解析嵌套子目录 WindowsApps 路径");
        assert_eq!(parsed_codex.0, "OpenAI.Codex");
        assert_eq!(parsed_codex.1, "2p2nqsd0c76g0");
        assert_eq!(parsed_codex.2, r"app\ChatGPT.exe");

        assert!(parse_windowsapps_path(r"C:\Program Files\Git\git.exe").is_none());

        let xml = r#"
<Package>
  <Applications>
    <Application Id="App" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication">
    </Application>
    <Application Id="Helper" Executable="app\helper.exe" />
  </Applications>
</Package>"#;
        let apps = parse_appx_manifest_applications(xml);
        assert_eq!(
            apps,
            vec![
                ("App".to_string(), Some("app/ChatGPT.exe".to_string())),
                ("Helper".to_string(), Some(r"app\helper.exe".to_string())),
            ]
        );
    }
}
