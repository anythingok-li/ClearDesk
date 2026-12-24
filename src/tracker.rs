use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, FindWindowW, GetAncestor,
    GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, PostMessageW, SetForegroundWindow, SetWindowPos,
    ShowWindowAsync, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GA_ROOT,
    GA_ROOTOWNER, GWL_EXSTYLE, GW_OWNER, HWND_TOP, SET_WINDOW_POS_FLAGS, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_MINIMIZE, SW_RESTORE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_CLOSE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

use crate::app_msg::{
    WM_APP_RAISE_BOXES, WM_APP_SINK_BOXES, WM_APP_TASKBAR_MOVED, WM_APP_WINDOWS_CHANGED,
};
use crate::util::normalize_path;
use crate::win32::{
    compute_attach_thread_ids, effective_foreground_app_window, get_process_exe_path_cached,
    get_window_class, get_window_title, get_window_uwp_identity, is_desktop_foreground, to_wide,
    AttachThreadInputGuard,
};
use crate::win32_raii::catch_ffi;

static COORD_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_WND_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone)]
pub struct RunningWindow {
    pub hwnd: HWND,
    pub title: String,
    pub exe_path: Option<String>,
    pub exe_key: String,
    /// UWP / Store / PWA / Electron 应用的 AppUserModelId（如有）
    pub aumid: Option<String>,
    pub is_minimized: bool,
    pub is_foreground: bool,
}

pub struct WindowTracker {
    hooks: Vec<HWINEVENTHOOK>,
    taskbar_hook: Option<HWINEVENTHOOK>,
    self_pid: u32,
}

impl WindowTracker {
    pub fn start(coord_hwnd: HWND) -> Self {
        COORD_HWND.store(coord_hwnd.0 as isize, Ordering::SeqCst);
        let self_pid = std::process::id();
        let mut hooks = Vec::new();
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        unsafe {
            for (min_ev, max_ev) in ranges {
                let h = SetWinEventHook(
                    min_ev,
                    max_ev,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if !h.0.is_null() {
                    hooks.push(h);
                }
            }
        }
        let mut tracker = Self {
            hooks,
            taskbar_hook: None,
            self_pid,
        };
        tracker.rebind_taskbar_hook();
        tracker
    }

    /// 仅将高噪声的 `EVENT_OBJECT_LOCATIONCHANGE` 绑定到 `Shell_TrayWnd` 所属 PID/TID，
    /// 彻底砍掉全系统 99.9% 无关窗口/控件移动引发的跨进程 IPC 唤醒。
    pub fn rebind_taskbar_hook(&mut self) {
        if let Some(old) = self.taskbar_hook.take() {
            unsafe {
                if !old.0.is_null() {
                    let _ = UnhookWinEvent(old);
                }
            }
        }
        unsafe {
            let tray_cls = to_wide("Shell_TrayWnd");
            if let Ok(th) = FindWindowW(PCWSTR(tray_cls.as_ptr()), PCWSTR::null()) {
                if !th.0.is_null() {
                    TRAY_WND_HWND.store(th.0 as isize, Ordering::SeqCst);
                    let mut tray_pid = 0u32;
                    let tray_tid = GetWindowThreadProcessId(th, Some(&mut tray_pid));
                    if tray_pid != 0 && tray_tid != 0 {
                        let h = SetWinEventHook(
                            EVENT_OBJECT_LOCATIONCHANGE,
                            EVENT_OBJECT_LOCATIONCHANGE,
                            None,
                            Some(win_event_proc),
                            tray_pid,
                            tray_tid,
                            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                        );
                        if !h.0.is_null() {
                            self.taskbar_hook = Some(h);
                        }
                    }
                    return;
                }
            }
            TRAY_WND_HWND.store(0, Ordering::SeqCst);
        }
    }

    /// 核验已绑定的 `Shell_TrayWnd` 句柄是否仍有效；若 Explorer 重启或此前绑定落空则立即重绑
    pub fn ensure_taskbar_hook_alive(&mut self) {
        let raw = TRAY_WND_HWND.load(Ordering::Acquire);
        let valid = raw != 0
            && self.taskbar_hook.is_some()
            && unsafe { IsWindow(HWND(raw as *mut c_void)).as_bool() };
        if !valid {
            self.rebind_taskbar_hook();
        }
    }

    /// 显式停用并清零全局句柄（务必在 `DestroyWindow(coord_hwnd)` 之前调用，消除退场竞态）
    pub fn stop(&mut self) {
        COORD_HWND.store(0, Ordering::SeqCst);
        TRAY_WND_HWND.store(0, Ordering::SeqCst);
        unsafe {
            if let Some(h) = self.taskbar_hook.take() {
                if !h.0.is_null() {
                    let _ = UnhookWinEvent(h);
                }
            }
            for h in self.hooks.drain(..) {
                if !h.0.is_null() {
                    let _ = UnhookWinEvent(h);
                }
            }
        }
    }

    pub fn snapshot(&self) -> Vec<RunningWindow> {
        enumerate_app_windows(self.self_pid)
    }
}

impl Drop for WindowTracker {
    fn drop(&mut self) {
        self.stop();
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    catch_ffi((), || {
        // OBJID_WINDOW == 0
        if id_object != 0 || hwnd.0.is_null() {
            return;
        }
        let target_raw = COORD_HWND.load(Ordering::Acquire);
        if target_raw == 0 {
            return;
        }
        let coord = HWND(target_raw as *mut c_void);

        if event == EVENT_OBJECT_LOCATIONCHANGE {
            let tray_raw = TRAY_WND_HWND.load(Ordering::Relaxed);
            if tray_raw != 0 && hwnd.0 as isize == tray_raw {
                let _ = PostMessageW(coord, WM_APP_TASKBAR_MOVED, WPARAM(0), LPARAM(0));
            }
            return;
        }

        // 过滤子控件噪声事件（仅顶层窗口变化才影响 Dock 与 Z-Order，大幅降低后台唤醒）
        if matches!(
            event,
            EVENT_OBJECT_CREATE..=EVENT_OBJECT_HIDE
                | EVENT_OBJECT_NAMECHANGE
                | EVENT_OBJECT_CLOAKED
                | EVENT_OBJECT_UNCLOAKED
        ) {
            let root = GetAncestor(hwnd, GA_ROOT);
            if !root.0.is_null() && root != hwnd {
                return;
            }
            if event == EVENT_OBJECT_NAMECHANGE && !IsWindowVisible(hwnd).as_bool() {
                return;
            }
        }

        if event == EVENT_SYSTEM_FOREGROUND
            || event == EVENT_OBJECT_CLOAKED
            || event == EVENT_OBJECT_UNCLOAKED
        {
            if is_desktop_foreground() {
                let _ = PostMessageW(coord, WM_APP_RAISE_BOXES, WPARAM(0), LPARAM(0));
            } else {
                let _ = PostMessageW(coord, WM_APP_SINK_BOXES, WPARAM(0), LPARAM(0));
            }
        } else if event == EVENT_SYSTEM_MINIMIZEEND && !is_desktop_foreground() {
            let _ = PostMessageW(coord, WM_APP_SINK_BOXES, WPARAM(0), LPARAM(0));
        }
        // wparam = 1 表示仅标题改动（无需做桌面层 Z-Order 遍历），wparam = 0 表示窗口结构/前景变化
        let name_only = usize::from(event == EVENT_OBJECT_NAMECHANGE);
        let _ = PostMessageW(coord, WM_APP_WINDOWS_CHANGED, WPARAM(name_only), LPARAM(0));
    });
}

struct EnumCtx {
    self_pid: u32,
    foreground: HWND,
    out: Vec<RunningWindow>,
}

pub fn enumerate_app_windows(self_pid: u32) -> Vec<RunningWindow> {
    let foreground = unsafe { GetForegroundWindow() };
    let mut ctx = EnumCtx {
        self_pid,
        foreground,
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_cb),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        );
    }
    ctx.out
}

unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    catch_ffi(BOOL(1), || {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);

        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let is_app_window = (ex_style & WS_EX_APPWINDOW.0) != 0;
        let is_tool_window = (ex_style & WS_EX_TOOLWINDOW.0) != 0;
        let is_no_activate = (ex_style & WS_EX_NOACTIVATE.0) != 0;

        if is_tool_window && !is_app_window {
            return BOOL(1);
        }
        if is_no_activate && !is_app_window {
            return BOOL(1);
        }

        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            if !owner.0.is_null() && !is_app_window {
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

        let title = get_window_title(hwnd);
        if title.trim().is_empty() {
            return BOOL(1);
        }

        let cls = get_window_class(hwnd);
        if matches!(
            cls.as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Windows.UI.Core.CoreWindow"
                | "ApplicationManager_DesktopShellWindow"
        ) {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 1 || h <= 1 {
                return BOOL(1);
            }
        }

        let host_exe_path = get_process_exe_path_cached(hwnd);
        let uwp = get_window_uwp_identity(hwnd, host_exe_path.as_deref());
        let is_uwp_host = host_exe_path
            .as_deref()
            .map(|p| normalize_path(p).ends_with("applicationframehost.exe"))
            .unwrap_or(false);

        let exe_path = if is_uwp_host {
            uwp.real_exe_path.or(host_exe_path)
        } else {
            host_exe_path
        };

        let exe_key = if is_uwp_host {
            if let Some(ref aumid) = uwp.aumid {
                format!("aumid:{}", aumid.to_ascii_lowercase())
            } else if let Some(ref p) = exe_path {
                let norm = normalize_path(p);
                if norm.ends_with("applicationframehost.exe") {
                    format!("uwp_hwnd:{:x}", hwnd.0 as usize)
                } else {
                    norm
                }
            } else {
                format!("hwnd:{:x}", hwnd.0 as usize)
            }
        } else {
            exe_path
                .as_deref()
                .map(normalize_path)
                .unwrap_or_else(|| format!("hwnd:{:x}", hwnd.0 as usize))
        };

        let is_minimized = IsIconic(hwnd).as_bool();
        let is_foreground = hwnd == ctx.foreground;

        ctx.out.push(RunningWindow {
            hwnd,
            title,
            exe_path,
            exe_key,
            aumid: uwp.aumid,
            is_minimized,
            is_foreground,
        });

        BOOL(1)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleDecision {
    Minimize(usize),
    Activate(usize),
}

/// 纯逻辑：根据有效前台窗口（或其根拥有者）与各候选窗口的最小化状态决定最小化 / 轮换 / 激活
fn decide_toggle_action(
    alive: &[(isize, bool)],
    effective_fg: Option<isize>,
    effective_fg_root_owner: Option<isize>,
) -> Option<ToggleDecision> {
    if alive.is_empty() {
        return None;
    }
    if let Some(pos) = alive.iter().position(|&(hwnd, iconic)| {
        !iconic
            && (effective_fg == Some(hwnd)
                || (effective_fg_root_owner.is_some() && effective_fg_root_owner == Some(hwnd)))
    }) {
        if alive.len() == 1 {
            return Some(ToggleDecision::Minimize(0));
        }
        return Some(ToggleDecision::Activate((pos + 1) % alive.len()));
    }
    let idx = alive.iter().position(|&(_, iconic)| !iconic).unwrap_or(0);
    Some(ToggleDecision::Activate(idx))
}

fn minimize_window_smooth_async(hwnd: HWND) -> bool {
    unsafe {
        // 直接使用异步 SW_MINIMIZE：避免 Electron/Chromium（如 Antigravity）自定义标题栏偶发忽略 WM_SYSCOMMAND(SC_MINIMIZE)
        ShowWindowAsync(hwnd, SW_MINIMIZE).as_bool()
    }
}

pub fn toggle_or_focus_windows(windows: &[RunningWindow]) -> bool {
    let mut alive: Vec<&RunningWindow> = windows
        .iter()
        .filter(|w| unsafe { !w.hwnd.0.is_null() && IsWindow(w.hwnd).as_bool() })
        .collect();
    if alive.is_empty() {
        return false;
    }
    // 按稳定的 HWND 顺序排列后再轮换：彻底修复 EnumWindows Z-Order 动态跳位导致 3+ 窗口只在最近 2 个间死循环的 Bug
    alive.sort_by_key(|w| w.hwnd.0 as usize);
    unsafe {
        let effective_fg = effective_foreground_app_window(std::process::id());
        let effective_fg_root = effective_fg.and_then(|h| {
            let root = GetAncestor(h, GA_ROOTOWNER);
            (!root.0.is_null()).then_some(root.0 as isize)
        });
        let alive_meta: Vec<(isize, bool)> = alive
            .iter()
            .map(|w| (w.hwnd.0 as isize, IsIconic(w.hwnd).as_bool()))
            .collect();
        match decide_toggle_action(
            &alive_meta,
            effective_fg.map(|h| h.0 as isize),
            effective_fg_root,
        ) {
            Some(ToggleDecision::Minimize(idx)) => {
                minimize_window_smooth_async(alive[idx].hwnd);
                true
            }
            Some(ToggleDecision::Activate(idx)) => activate_window(alive[idx].hwnd),
            None => false,
        }
    }
}

/// 纯逻辑：根据窗口还原状态决定 `SetWindowPos` 标志。
/// 仍处于最小化态时返回 `None`，避免提前发 `SWP_SHOWWINDOW` 干扰异步还原并触发任务栏闪烁；
/// 刚脱离最小化态时省略 `SWP_SHOWWINDOW`，仅做 Z-Order 提升。
fn restore_swp_flags(still_iconic: bool, was_iconic: bool) -> Option<SET_WINDOW_POS_FLAGS> {
    if still_iconic {
        None
    } else if was_iconic {
        Some(SWP_NOMOVE | SWP_NOSIZE)
    } else {
        Some(SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW)
    }
}

/// 分层激活目标应用窗口（保留 Dock 的 `WS_EX_NOACTIVATE`，不模拟按键）：
/// 1. 仅当目标已最小化时调用 `ShowWindowAsync(SW_RESTORE)`，并短等（最多 150ms）其脱离最小化态，
///    避免在仍处于最小化态时发起前台激活导致竞态或任务栏闪烁，也不影响已最大化窗口；
/// 2. 脱离最小化后先走常规 `AllowSetForegroundWindow` + `SetForegroundWindow` + `BringWindowToTop`；
/// 3. 若因系统前景锁（如 `WS_EX_NOACTIVATE` 或超大 `ForegroundLockTimeout`）被拦截，
///    通过 RAII `AttachThreadInputGuard` 临时挂载当前前景线程与目标线程输入队列，
///    执行 `SetWindowPos(HWND_TOP)`（刚还原时不附带 `SWP_SHOWWINDOW`）+ `BringWindowToTop` + `SetForegroundWindow`，
///    离开作用域立即解绑。
pub fn activate_window(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        let mut target_pid = 0u32;
        let target_tid = GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        if target_pid != 0 {
            let _ = AllowSetForegroundWindow(target_pid);
        }

        let was_iconic = IsIconic(hwnd).as_bool();
        if was_iconic {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            for _ in 0..15 {
                if !IsWindow(hwnd).as_bool() {
                    return false;
                }
                if !IsIconic(hwnd).as_bool() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let still_iconic = was_iconic && IsIconic(hwnd).as_bool();

        if !still_iconic {
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
        }

        if !still_iconic && GetForegroundWindow() != hwnd {
            let fg = GetForegroundWindow();
            let fg_tid = if !fg.0.is_null() {
                GetWindowThreadProcessId(fg, None)
            } else {
                0
            };
            let cur_tid = GetCurrentThreadId();
            let attach_tids = compute_attach_thread_ids(cur_tid, fg_tid, target_tid);
            let _guards: Vec<AttachThreadInputGuard> = attach_tids
                .into_iter()
                .filter_map(|tid| AttachThreadInputGuard::attach(tid))
                .collect();
            if let Some(flags) = restore_swp_flags(still_iconic, was_iconic) {
                let _ = SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags);
            }
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }

        // 窗口仍存活时始终返回 true，避免因系统前台锁拒接 SetForegroundWindow 而误触发 fallback 新开实例
        true
    }
}

pub fn close_window(hwnd: HWND) {
    unsafe {
        if IsWindow(hwnd).as_bool() {
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_decision_handles_shell_fallback_minimize_cycle_and_restore() {
        // 单窗口且作为有效前台（含回退后的 Z-Order 顶层）→ 最小化
        assert_eq!(
            decide_toggle_action(&[(0x120136, false)], Some(0x120136), Some(0x120136)),
            Some(ToggleDecision::Minimize(0))
        );
        // 前台是其拥有的子弹窗（GA_ROOTOWNER 命中主窗口）→ 最小化
        assert_eq!(
            decide_toggle_action(&[(0x120136, false)], Some(0x999999), Some(0x120136)),
            Some(ToggleDecision::Minimize(0))
        );
        // 另一个应用才是顶层有效前台 → 激活目标应用而不是误最小化
        assert_eq!(
            decide_toggle_action(&[(0x120136, false)], Some(0xABCDEF), Some(0xABCDEF)),
            Some(ToggleDecision::Activate(0))
        );
        // 已最小化 → 还原激活
        assert_eq!(
            decide_toggle_action(&[(0x120136, true)], Some(0x120136), Some(0x120136)),
            Some(ToggleDecision::Activate(0))
        );
        // 多窗口且第 0 个在前台 → 循环切换到第 1 个
        assert_eq!(
            decide_toggle_action(
                &[(0x100, false), (0x200, false)],
                Some(0x100),
                Some(0x100)
            ),
            Some(ToggleDecision::Activate(1))
        );
        // 3+ 窗口按稳定 HWND 排序后，每次点击依次轮换 0 -> 1 -> 2 -> 0，绝不在前两个间死循环
        let three = [(0x100, false), (0x200, false), (0x300, false)];
        assert_eq!(
            decide_toggle_action(&three, Some(0x100), Some(0x100)),
            Some(ToggleDecision::Activate(1))
        );
        assert_eq!(
            decide_toggle_action(&three, Some(0x200), Some(0x200)),
            Some(ToggleDecision::Activate(2))
        );
        assert_eq!(
            decide_toggle_action(&three, Some(0x300), Some(0x300)),
            Some(ToggleDecision::Activate(0))
        );
        assert_eq!(decide_toggle_action(&[], None, None), None);
    }

    #[test]
    fn activate_window_returns_false_for_null_and_invalid_hwnd() {
        assert!(!activate_window(HWND::default()));
        assert!(!activate_window(HWND(0xDEAD_BEEFusize as *mut c_void)));
    }

    #[test]
    fn restore_swp_flags_skips_show_while_iconic_or_just_restored() {
        assert_eq!(restore_swp_flags(true, true), None);
        assert_eq!(restore_swp_flags(true, false), None);
        assert_eq!(restore_swp_flags(false, true), Some(SWP_NOMOVE | SWP_NOSIZE));
        assert_eq!(
            restore_swp_flags(false, false),
            Some(SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW)
        );
    }
}
