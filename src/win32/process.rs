use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::{PCSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE, HWND, LPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId};

use super::shell::{resolve_verified_direct_exe, PKEY_APP_USER_MODEL_ID};
use super::{from_wide_slice, get_window_class, to_wide};
use crate::util::normalize_path;
use crate::win32_raii::{catch_ffi, OwnedHandle};

fn is_protected_system_exe(exe_name_lower: &str) -> bool {
    matches!(
        exe_name_lower,
        "explorer.exe"
            | "dwm.exe"
            | "csrss.exe"
            | "winlogon.exe"
            | "wininit.exe"
            | "svchost.exe"
            | "services.exe"
            | "lsass.exe"
            | "smss.exe"
            | "sihost.exe"
            | "ctfmon.exe"
            | "taskmgr.exe"
            | "conhost.exe"
            | "fontdrvhost.exe"
            | "system"
            | "rust-desk.exe"
            | "cleardesk.exe"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetProcessInfo {
    pub pid: u32,
    pub exe_path: String,
}

fn get_exe_path_from_handle(proc: HANDLE) -> Option<String> {
    let mut cap = 1024usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut size = buf.len() as u32;
        let res = unsafe {
            QueryFullProcessImageNameW(
                proc,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
        };
        match res {
            Ok(()) if size > 0 => {
                let len = (size as usize).min(buf.len());
                return Some(from_wide_slice(&buf[..len]));
            }
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && cap < 32768 => {
                cap *= 2;
            }
            _ => return None,
        }
    }
}

fn get_exe_path_by_pid(pid: u32) -> Option<String> {
    let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let owned = OwnedHandle(proc);
    get_exe_path_from_handle(owned.get())
}

fn process_creation_time(proc: HANDLE) -> u64 {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(proc, &mut create, &mut exit, &mut kernel, &mut user).is_ok() } {
        ((create.dwHighDateTime as u64) << 32) | (create.dwLowDateTime as u64)
    } else {
        0
    }
}

type GetApplicationUserModelIdFn =
    unsafe extern "system" fn(HANDLE, *mut u32, *mut u16) -> i32;

fn get_process_aumid_from_handle(proc: HANDLE) -> Option<String> {
    static FN: OnceLock<Option<GetApplicationUserModelIdFn>> = OnceLock::new();
    let func = (*FN.get_or_init(|| unsafe {
        let k32 = to_wide("kernel32.dll");
        let hmod = GetModuleHandleW(windows::core::PCWSTR(k32.as_ptr())).ok()?;
        let p = GetProcAddress(hmod, PCSTR(b"GetApplicationUserModelId\0".as_ptr()))?;
        Some(std::mem::transmute::<_, GetApplicationUserModelIdFn>(p))
    }))?;
    let mut len: u32 = 256;
    let mut buf = vec![0u16; len as usize];
    let rc = unsafe { func(proc, &mut len, buf.as_mut_ptr()) };
    if rc == ERROR_INSUFFICIENT_BUFFER.0 as i32 && len > 0 && len <= 4096 {
        buf.resize(len as usize, 0);
        let rc2 = unsafe { func(proc, &mut len, buf.as_mut_ptr()) };
        if rc2 != 0 {
            return None;
        }
    } else if rc != 0 {
        return None;
    }
    let s = from_wide_slice(&buf);
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

struct CachedPidInfo {
    path: Option<String>,
    aumid: Option<String>,
    _creation_time: u64,
    checked_at: Instant,
}

thread_local! {
    static PID_INFO_CACHE: RefCell<HashMap<u32, CachedPidInfo>> = RefCell::new(HashMap::new());
}

const PID_CACHE_TTL: Duration = Duration::from_secs(8);

fn query_pid_info_cached(hwnd: HWND) -> (Option<String>, Option<String>) {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return (None, None);
    }
    if let Some(hit) = PID_INFO_CACHE.with(|cell| {
        cell.borrow()
            .get(&pid)
            .filter(|e| e.checked_at.elapsed() < PID_CACHE_TTL)
            .map(|e| (e.path.clone(), e.aumid.clone()))
    }) {
        return hit;
    }
    let (path, aumid, ctime) =
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(proc) => {
                let owned = OwnedHandle(proc);
                let p = get_exe_path_from_handle(owned.get());
                let a = get_process_aumid_from_handle(owned.get());
                let ct = process_creation_time(owned.get());
                (p, a, ct)
            }
            Err(_) => (None, None, 0),
        };
    PID_INFO_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 256 {
            map.retain(|_, v| v.checked_at.elapsed() < PID_CACHE_TTL);
        }
        map.insert(
            pid,
            CachedPidInfo {
                path: path.clone(),
                aumid: aumid.clone(),
                _creation_time: ctime,
                checked_at: Instant::now(),
            },
        );
    });
    (path, aumid)
}

/// 带短时效线程局部缓存的进程路径查询（供 `WindowTracker` 高频枚举复用，免除每 65ms 反复 `OpenProcess`）
pub fn get_process_exe_path_cached(hwnd: HWND) -> Option<String> {
    query_pid_info_cached(hwnd).0
}

/// 复用同一进程缓存读取 MSIX/UWP 进程的真实 AppUserModelId（覆盖未设置窗口属性的 WinUI3 应用如 Windows Terminal / Codex）
pub fn get_process_aumid_cached(hwnd: HWND) -> Option<String> {
    query_pid_info_cached(hwnd).1
}

#[derive(Clone, Debug, Default)]
pub struct UwpWindowIdentity {
    pub aumid: Option<String>,
    pub real_exe_path: Option<String>,
}

fn query_window_aumid_prop(hwnd: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let pv = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let s = pv.to_string();
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// 针对 `ApplicationFrameWindow`（UWP / Store 应用）及带显式/包级 AUMID 的现代应用（Windows Terminal / Codex / PWA / Electron），
/// 提取真实 `AppUserModelId` 与内嵌 `CoreWindow` 子进程路径，彻底避免 UWP 坍缩或 MSIX 进程漏匹配。
pub fn get_window_uwp_identity(hwnd: HWND, host_exe_path: Option<&str>) -> UwpWindowIdentity {
    let mut out = UwpWindowIdentity {
        aumid: query_window_aumid_prop(hwnd),
        real_exe_path: None,
    };

    let is_uwp_host = host_exe_path
        .map(|p| normalize_path(p).ends_with("applicationframehost.exe"))
        .unwrap_or(false);
    if !is_uwp_host {
        if out.aumid.is_none() {
            out.aumid = get_process_aumid_cached(hwnd);
        }
        return out;
    }

    let mut host_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut host_pid));
    }

    struct ChildCtx {
        host_pid: u32,
        child_hwnd: Option<HWND>,
        child_pid: u32,
    }
    let mut ctx = ChildCtx {
        host_pid,
        child_hwnd: None,
        child_pid: 0,
    };

    unsafe extern "system" fn enum_child(child: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut ChildCtx);
            let mut pid = 0u32;
            GetWindowThreadProcessId(child, Some(&mut pid));
            if pid != 0 && pid != ctx.host_pid {
                let cls = get_window_class(child);
                if cls == "Windows.UI.Core.CoreWindow" || ctx.child_hwnd.is_none() {
                    ctx.child_hwnd = Some(child);
                    ctx.child_pid = pid;
                    if cls == "Windows.UI.Core.CoreWindow" {
                        return BOOL(0);
                    }
                }
            }
            BOOL(1)
        })
    }

    unsafe {
        let _ = EnumChildWindows(hwnd, Some(enum_child), LPARAM(&mut ctx as *mut ChildCtx as isize));
    }

    if let Some(ch) = ctx.child_hwnd {
        if out.aumid.is_none() {
            out.aumid = query_window_aumid_prop(ch).or_else(|| get_process_aumid_cached(ch));
        }
        out.real_exe_path = get_process_exe_path_cached(ch);
    }
    out
}

pub(crate) fn process_path_matches_target(
    proc_exe_path: &str,
    exact_exe_paths: &[String],
) -> bool {
    let proc_norm = normalize_path(proc_exe_path);
    if let Some(fname) = Path::new(&proc_norm).file_name().and_then(|s| s.to_str()) {
        if is_protected_system_exe(fname) {
            return false;
        }
    } else {
        return false;
    }

    exact_exe_paths.iter().any(|p| p == &proc_norm)
}

pub fn find_running_processes_for_target(
    target_path: Option<&str>,
    visible_windows: &[HWND],
) -> Vec<TargetProcessInfo> {
    let self_pid = std::process::id();
    let mut results: Vec<TargetProcessInfo> = Vec::new();
    let mut exact_exe_paths: Vec<String> = Vec::new();

    let push_exact = |exact_list: &mut Vec<String>, raw_path: &str| {
        let norm = normalize_path(raw_path);
        if let Some(fname) = Path::new(&norm).file_name().and_then(|s| s.to_str()) {
            if fname.ends_with(".exe")
                && !is_protected_system_exe(fname)
                && !exact_list.contains(&norm)
            {
                exact_list.push(norm);
            }
        }
    };

    for &hwnd in visible_windows {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == self_pid {
            continue;
        }
        if let Some(p) = get_exe_path_by_pid(pid) {
            let norm = normalize_path(&p);
            let is_prot = Path::new(&norm)
                .file_name()
                .and_then(|s| s.to_str())
                .map(is_protected_system_exe)
                .unwrap_or(true);
            if is_prot {
                continue;
            }
            push_exact(&mut exact_exe_paths, &p);
            if !results.iter().any(|r| r.pid == pid) {
                results.push(TargetProcessInfo { pid, exe_path: p });
            }
        }
    }

    // 仅采信直接 .exe 或 .lnk 直接指向的 .exe，绝不采信脚本内容提取或同目录同名推测
    if let Some(raw_target) = target_path {
        if let Some(verified_exe) = resolve_verified_direct_exe(raw_target) {
            push_exact(&mut exact_exe_paths, &verified_exe);
        }
    }

    if exact_exe_paths.is_empty() {
        return results;
    }

    unsafe {
        if let Ok(snap_raw) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            if !snap_raw.is_invalid() {
                let snap = OwnedHandle(snap_raw);
                let mut pe = PROCESSENTRY32W {
                    dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                if Process32FirstW(snap.get(), &mut pe).is_ok() {
                    loop {
                        let pid = pe.th32ProcessID;
                        if pid != 0 && pid != self_pid && !results.iter().any(|r| r.pid == pid) {
                            let snap_name = from_wide_slice(&pe.szExeFile).to_ascii_lowercase();
                            let name_candidate = exact_exe_paths.iter().any(|p| {
                                Path::new(p)
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .map(|f| f == snap_name)
                                    .unwrap_or(false)
                            });

                            if name_candidate {
                                if let Some(full_exe) = get_exe_path_by_pid(pid) {
                                    if process_path_matches_target(&full_exe, &exact_exe_paths) {
                                        results.push(TargetProcessInfo {
                                            pid,
                                            exe_path: full_exe,
                                        });
                                    }
                                }
                            }
                        }
                        if Process32NextW(snap.get(), &mut pe).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }

    results
}

/// 彻底结束已确认的进程列表：在同一进程句柄上二次复核完整镜像路径（防 PID 复用与受保护系统进程误杀）
pub fn terminate_app_processes(targets: &[TargetProcessInfo]) -> usize {
    let self_pid = std::process::id();
    let mut killed = 0usize;
    unsafe {
        for t in targets {
            if t.pid == 0 || t.pid == self_pid {
                continue;
            }
            let expected_norm = normalize_path(&t.exe_path);
            let Ok(h_raw) = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                t.pid,
            ) else {
                continue;
            };
            let handle = OwnedHandle(h_raw);
            let verified = get_exe_path_from_handle(handle.get()).is_some_and(|actual_path| {
                let actual_norm = normalize_path(&actual_path);
                let is_prot = Path::new(&actual_norm)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(is_protected_system_exe)
                    .unwrap_or(true);
                !is_prot && actual_norm == expected_norm
            });
            if verified && TerminateProcess(handle.get(), 1).is_ok() {
                killed += 1;
            }
        }
    }
    killed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_system_exes_are_never_terminated() {
        assert!(is_protected_system_exe("explorer.exe"));
        assert!(is_protected_system_exe("rust-desk.exe"));
        assert!(is_protected_system_exe("cleardesk.exe"));
        assert!(is_protected_system_exe("dwm.exe"));
        assert!(is_protected_system_exe("sihost.exe"));
        assert!(is_protected_system_exe("taskmgr.exe"));
        assert!(!is_protected_system_exe("wechat.exe"));
        assert!(!is_protected_system_exe("chrome.exe"));
    }

    #[test]
    fn process_path_matching_isolates_same_exe_name_across_dirs() {
        let exact = vec![normalize_path(r"D:\Tools\V1\studio.exe")];
        assert!(process_path_matches_target(r"D:\Tools\V1\studio.exe", &exact));
        assert!(!process_path_matches_target(r"E:\Tools\V2\studio.exe", &exact));
        assert!(!process_path_matches_target(
            r"C:\Windows\explorer.exe",
            &[normalize_path(r"C:\Windows\explorer.exe")],
        ));
    }
}
