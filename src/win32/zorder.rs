use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetWindowPos,
    GWL_EXSTYLE, GW_OWNER, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

use super::{get_window_class, to_wide};
use crate::win32_raii::catch_ffi;

thread_local! {
    static RAISING_HWND: Cell<isize> = const { Cell::new(0) };
    static RAISING_BATCH: Cell<bool> = const { Cell::new(false) };
    static LOWEST_APP_CACHE: Cell<(Option<isize>, Option<Instant>)> = const { Cell::new((None, None)) };
}

fn defview_class_wide() -> &'static [u16] {
    static CLS: OnceLock<Vec<u16>> = OnceLock::new();
    CLS.get_or_init(|| to_wide("SHELLDLL_DefView"))
}

#[inline]
unsafe fn class_matches_ascii(hwnd: HWND, targets: &[&str]) -> bool {
    let mut buf = [0u16; 96];
    let len = (GetClassNameW(hwnd, &mut buf).max(0) as usize).min(buf.len());
    targets.iter().any(|&t| {
        let bytes = t.as_bytes();
        len == bytes.len() && buf[..len].iter().zip(bytes).all(|(&w, &b)| w == b as u16)
    })
}

pub fn is_window_topmost(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe { (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0 }
}

/// 判断当前前台是否为 Windows 开始菜单、搜索框或托盘溢出等系统浮层（用于让 Dock 暂让层级防遮挡）。
/// 特意排除 `Shell_TrayWnd` / `Shell_SecondaryTrayWnd`，以便唤出自动隐藏任务栏时 Dock 能同步浮现。
pub fn is_shell_menu_or_search_foreground() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        class_matches_ascii(
            fg,
            &[
                "Windows.UI.Core.CoreWindow",
                "XamlExplorerHostIslandWindow_WASDK",
                "XamlExplorerHostIslandWindow",
                "NotifyIconOverflowWindow",
                "TopLevelWindowForOverflowXamlIsland",
            ],
        )
    }
}

struct RaisingGuard(isize);
impl Drop for RaisingGuard {
    fn drop(&mut self) {
        RAISING_HWND.with(|c| c.set(self.0));
    }
}

struct RaisingBatchGuard(bool);
impl Drop for RaisingBatchGuard {
    fn drop(&mut self) {
        RAISING_BATCH.with(|c| c.set(self.0));
    }
}

/// 独立于 APP RefCell 锁的安全窗口 Z-Order 放置
pub fn place_window_at_z_anchor(hwnd: HWND, insert_after: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let prev = RAISING_HWND.with(|c| {
        let old = c.get();
        c.set(hwnd.0 as isize);
        old
    });
    let _guard = RaisingGuard(prev);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 在不激活、不抢占 Z-Order 顶部的前提下显示窗口并同步锚定到 `insert_after` 正后方
/// （取代 `ShowWindow(SW_SHOWNOACTIVATE)`，避免新显示/退出全屏的窗口瞬间弹到浏览器等外部应用之前）
pub fn show_window_at_z_anchor(hwnd: HWND, insert_after: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let prev = RAISING_HWND.with(|c| {
        let old = c.get();
        c.set(hwnd.0 as isize);
        old
    });
    let _guard = RaisingGuard(prev);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// 批量按序放置一组桌面窗口到 `insert_after` 正后方（保序不翻转）：
/// 逆序将每个窗口直接插入 `insert_after` 之后，避免 `DeferWindowPos` 同一 HDWP 内链式引用前序移动窗口
/// 在跨进程外部应用锚点下失效或漂移到 Z 顶部；对外部应用句柄与 `HWND_TOP` 均 100% 稳定。
pub fn place_windows_in_z_chain(hwnds: &[HWND], insert_after: HWND) {
    if hwnds.is_empty() {
        return;
    }
    let prev_batch = RAISING_BATCH.with(|c| {
        let old = c.get();
        c.set(true);
        old
    });
    let _guard = RaisingBatchGuard(prev_batch);

    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        if insert_after != HWND_TOP && !IsWindow(insert_after).as_bool() {
            return;
        }
        for &h in hwnds.iter().rev() {
            if h.0.is_null() || h == insert_after || !IsWindow(h).as_bool() {
                continue;
            }
            let _ = SetWindowPos(h, insert_after, 0, 0, 0, 0, flags);
        }
    }
}

/// 在设置初始矩形的同时将桌面组件精准放入“外部普通应用正下方、桌面壁纸层正上方”，
/// 彻底避免启动、Win+D 或 `WM_COMMAND(0x7402)` 刷新桌面后因 `HWND_BOTTOM` 沉到壁纸背面。
pub fn place_window_in_desktop_layer_rect(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    if hwnd.0.is_null() {
        return;
    }
    let anchor = desktop_layer_z_anchor(std::process::id());
    let prev = RAISING_HWND.with(|c| {
        let old = c.get();
        c.set(hwnd.0 as isize);
        old
    });
    unsafe {
        let _ = SetWindowPos(hwnd, anchor, x, y, w, h, SWP_NOACTIVATE);
    }
    RAISING_HWND.with(|c| c.set(prev));
}

/// 将桌面组件沉到所有外部普通应用正下方，同时绝不沉到桌面壁纸层（Progman/WorkerW）背面
pub fn sink_window_to_bottom(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let anchor = desktop_layer_z_anchor(std::process::id());
    place_window_at_z_anchor(hwnd, anchor);
}

/// 计算桌面层组件（格子/时钟/自由图标）的安全插入锚点：
/// - 桌面上方有可见未最小化外部普通应用 → 插在最底层那个外部应用正后方（不挡应用且在壁纸之上）；
/// - 桌面上方无外部普通应用（纯桌面 / Win+D 后 / 全部最小化）→ 插在 `HWND_TOP`（稳稳浮于壁纸之上，仍在 TOPMOST 任务栏之下）。
pub fn desktop_layer_z_anchor(self_pid: u32) -> HWND {
    lowest_visible_external_app_above_desktop(self_pid).unwrap_or(HWND_TOP)
}

pub fn is_window_raising(hwnd: HWND) -> bool {
    !hwnd.0.is_null()
        && (RAISING_BATCH.with(|c| c.get()) || RAISING_HWND.with(|c| c.get() == hwnd.0 as isize))
}

#[derive(Debug, Clone, Copy)]
pub struct DesktopLayerZInspect {
    pub any_covered_by_desktop: bool,
    pub any_above_external_app: bool,
    pub lowest_external_app: Option<HWND>,
}

/// 单次 `EnumWindows` 同时完成三项检测（取代旧版对 K 个窗口跑 K+1 次 `EnumWindows`）：
/// 1. 判断壁纸层（Progman/WorkerW）是否排在任意一个自研桌面组件之前（如 Win+D 后）；
/// 2. 判断是否有任意自研桌面组件意外浮在外部普通应用窗口之上；
/// 3. 找出壁纸层之上最底层的可见外部普通应用窗口作为安全 Z 锚点。
pub fn inspect_desktop_layer_z_order(self_pid: u32, own_hwnds: &[HWND]) -> DesktopLayerZInspect {
    struct Ctx<'a> {
        self_pid: u32,
        own_hwnds: &'a [HWND],
        fg_desktop: HWND,
        defview_cls: &'static [u16],
        seen_own_count: usize,
        desktop_reached: bool,
        any_covered: bool,
        any_above_app: bool,
        lowest_app: Option<HWND>,
    }
    let mut ctx = Ctx {
        self_pid,
        own_hwnds,
        fg_desktop: foreground_desktop_host(),
        defview_cls: defview_class_wide(),
        seen_own_count: 0,
        desktop_reached: false,
        any_covered: false,
        any_above_app: false,
        lowest_app: None,
    };

    unsafe extern "system" fn cb(h: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
            if ctx.own_hwnds.contains(&h) {
                ctx.seen_own_count += 1;
                if ctx.desktop_reached {
                    ctx.any_covered = true;
                    return BOOL(0);
                }
                return BOOL(1);
            }

            if !ctx.desktop_reached {
                let mut cls_buf = [0u16; 96];
                let len = (GetClassNameW(h, &mut cls_buf).max(0) as usize).min(cls_buf.len());
                let is_progman = len == 7
                    && cls_buf[..7]
                        .iter()
                        .zip(b"Progman")
                        .all(|(&w, &b)| w == b as u16);
                let is_workerw = len == 7
                    && cls_buf[..7]
                        .iter()
                        .zip(b"WorkerW")
                        .all(|(&w, &b)| w == b as u16);

                if is_progman || is_workerw || (!ctx.fg_desktop.0.is_null() && h == ctx.fg_desktop) {
                    let cls_str = if is_progman {
                        "Progman"
                    } else if is_workerw {
                        "WorkerW"
                    } else {
                        ""
                    };
                    if is_desktop_host_hwnd(h, cls_str, ctx.fg_desktop, ctx.defview_cls) {
                        ctx.desktop_reached = true;
                        if ctx.seen_own_count < ctx.own_hwnds.len() {
                            // 尚有自研窗口未出现，说明它们位于壁纸层之后
                            ctx.any_covered = true;
                        }
                        return BOOL(0);
                    }
                    return BOOL(1);
                }

                if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                    return BOOL(1);
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                if pid == 0 || pid == ctx.self_pid {
                    return BOOL(1);
                }

                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                if (ex & WS_EX_TOPMOST.0) != 0 || (ex & WS_EX_TRANSPARENT.0) != 0 {
                    return BOOL(1);
                }
                let is_app = (ex & WS_EX_APPWINDOW.0) != 0;
                if ((ex & WS_EX_TOOLWINDOW.0) != 0 || (ex & WS_EX_NOACTIVATE.0) != 0) && !is_app {
                    return BOOL(1);
                }
                if let Ok(owner) = GetWindow(h, GW_OWNER) {
                    if !owner.0.is_null() && !is_app {
                        return BOOL(1);
                    }
                }

                let cls = super::from_wide_slice(&cls_buf[..len]);
                if is_shell_overlay_class(&cls) {
                    return BOOL(1);
                }

                let mut cloaked: u32 = 0;
                if DwmGetWindowAttribute(
                    h,
                    DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut c_void,
                    std::mem::size_of::<u32>() as u32,
                )
                .is_ok()
                    && cloaked != 0
                {
                    return BOOL(1);
                }

                let mut r = RECT::default();
                if GetWindowRect(h, &mut r).is_err()
                    || (r.right - r.left) < 20
                    || (r.bottom - r.top) < 20
                {
                    return BOOL(1);
                }

                if ctx.seen_own_count > 0 {
                    ctx.any_above_app = true;
                }
                ctx.lowest_app = Some(h);
            }
            BOOL(1)
        })
    }

    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
    }

    // 顺手刷新 25ms 短期锚点缓存，供紧随其后的 WM_WINDOWPOSCHANGING 零开销复用
    LOWEST_APP_CACHE.with(|c| {
        c.set((ctx.lowest_app.map(|h| h.0 as isize), Some(Instant::now())));
    });

    DesktopLayerZInspect {
        any_covered_by_desktop: ctx.any_covered,
        any_above_external_app: ctx.any_above_app,
        lowest_external_app: ctx.lowest_app,
    }
}

/// 25ms 极短时效缓存版 `lowest_visible_external_app_above_desktop`（供批量 `WM_WINDOWPOSCHANGING` 复用）
pub fn lowest_visible_external_app_above_desktop_cached(self_pid: u32) -> Option<HWND> {
    let hit = LOWEST_APP_CACHE.with(|c| {
        let (raw_opt, ts_opt) = c.get();
        if let Some(ts) = ts_opt {
            if ts.elapsed() < Duration::from_millis(25) {
                return Some(raw_opt.and_then(|raw| {
                    let h = HWND(raw as *mut c_void);
                    unsafe { IsWindow(h).as_bool() }.then_some(h)
                }));
            }
        }
        None
    });
    if let Some(cached) = hit {
        return cached;
    }
    let fresh = lowest_visible_external_app_above_desktop(self_pid);
    LOWEST_APP_CACHE.with(|c| {
        c.set((fresh.map(|h| h.0 as isize), Some(Instant::now())));
    });
    fresh
}

fn foreground_desktop_host() -> HWND {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return HWND::default();
        }
        let cls = get_window_class(fg);
        if cls == "WorkerW" || cls == "Progman" {
            fg
        } else {
            HWND::default()
        }
    }
}

fn is_wallpaper_host_dimensions(visible: bool, width: i32, height: i32) -> bool {
    visible && width >= 320 && height >= 200
}

unsafe fn is_desktop_host_hwnd(h: HWND, cls: &str, fg_desktop: HWND, defview_cls: &[u16]) -> bool {
    if !fg_desktop.0.is_null() && h == fg_desktop {
        return true;
    }
    if cls == "Progman" || cls == "WorkerW" {
        if let Ok(dv) = FindWindowExW(h, None, PCWSTR(defview_cls.as_ptr()), PCWSTR::null()) {
            if !dv.0.is_null() {
                return true;
            }
        }
        // Windows 10/11（特别是聚焦壁纸、幻灯片壁纸、Win+D 后）可能由不带 DefView 的全屏可见 Progman/WorkerW 绘制壁纸
        let vis = IsWindowVisible(h).as_bool();
        if vis {
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_ok()
                && is_wallpaper_host_dimensions(vis, r.right - r.left, r.bottom - r.top)
            {
                return true;
            }
        }
    }
    false
}

/// 检查真实桌面壁纸层在 Z-Order 上是否排在 `sample_hwnd` 之前（如 Win+D 显示桌面后）
#[cfg(test)]
pub fn is_desktop_covering_window(sample_hwnd: HWND) -> bool {
    if sample_hwnd.0.is_null() {
        return false;
    }
    struct CoverCtx {
        sample: HWND,
        fg_desktop: HWND,
        defview_cls: Vec<u16>,
        desktop_seen_first: bool,
    }
    let mut ctx = CoverCtx {
        sample: sample_hwnd,
        fg_desktop: foreground_desktop_host(),
        defview_cls: defview_class_wide().to_vec(),
        desktop_seen_first: false,
    };
    unsafe extern "system" fn cb(h: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut CoverCtx);
            if h == ctx.sample {
                ctx.desktop_seen_first = false;
                return BOOL(0);
            }
            let cls = get_window_class(h);
            if is_desktop_host_hwnd(h, &cls, ctx.fg_desktop, &ctx.defview_cls) {
                ctx.desktop_seen_first = true;
                return BOOL(0);
            }
            BOOL(1)
        })
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut CoverCtx as isize));
    }
    ctx.desktop_seen_first
}

/// 沿当前 Z-Order 查找位于真实桌面壁纸层之上的最底层可见外部普通应用窗口
pub fn lowest_visible_external_app_above_desktop(self_pid: u32) -> Option<HWND> {
    struct Ctx {
        self_pid: u32,
        fg_desktop: HWND,
        defview_cls: Vec<u16>,
        lowest_app: Option<HWND>,
    }
    let mut ctx = Ctx {
        self_pid,
        fg_desktop: foreground_desktop_host(),
        defview_cls: defview_class_wide().to_vec(),
        lowest_app: None,
    };

    unsafe extern "system" fn enum_cb(h: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            let cls = get_window_class(h);
            if is_desktop_host_hwnd(h, &cls, ctx.fg_desktop, &ctx.defview_cls) {
                return BOOL(0);
            }
            if cls == "Progman" || cls == "WorkerW" {
                return BOOL(1);
            }

            if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }

            if is_shell_overlay_class(&cls) {
                return BOOL(1);
            }

            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOPMOST.0) != 0 || (ex & WS_EX_TRANSPARENT.0) != 0 {
                return BOOL(1);
            }
            let is_app = (ex & WS_EX_APPWINDOW.0) != 0;
            if ((ex & WS_EX_TOOLWINDOW.0) != 0 || (ex & WS_EX_NOACTIVATE.0) != 0) && !is_app {
                return BOOL(1);
            }
            if let Ok(owner) = GetWindow(h, GW_OWNER) {
                if !owner.0.is_null() && !is_app {
                    return BOOL(1);
                }
            }

            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                h,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return BOOL(1);
            }

            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_err()
                || (r.right - r.left) < 20
                || (r.bottom - r.top) < 20
            {
                return BOOL(1);
            }

            ctx.lowest_app = Some(h);
            BOOL(1)
        })
    }

    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.lowest_app
}

pub fn is_shell_overlay_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationManager_DesktopShellWindow"
            | "ApplicationManager_ImmersiveShellWindow"
            | "XamlExplorerHostIslandWindow_WASDK"
            | "XamlExplorerHostIslandWindow"
    )
}

unsafe fn is_effective_app_hwnd(h: HWND, self_pid: u32, skip_owned: bool) -> bool {
    if h.0.is_null() || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if pid == 0 || pid == self_pid {
        return false;
    }
    let cls = get_window_class(h);
    if is_shell_overlay_class(&cls) {
        return false;
    }
    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let is_app = (ex & WS_EX_APPWINDOW.0) != 0;
    if skip_owned {
        if ((ex & WS_EX_TOOLWINDOW.0) != 0 || (ex & WS_EX_NOACTIVATE.0) != 0) && !is_app {
            return false;
        }
        if let Ok(owner) = GetWindow(h, GW_OWNER) {
            if !owner.0.is_null() && !is_app {
                return false;
            }
        }
    }
    let mut cloaked: u32 = 0;
    if DwmGetWindowAttribute(
        h,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut c_void,
        std::mem::size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return false;
    }
    let mut r = RECT::default();
    !(GetWindowRect(h, &mut r).is_err() || (r.right - r.left) < 20 || (r.bottom - r.top) < 20)
}

/// 查找按真实 Z-Order 位于最顶层的可见未最小化外部普通应用窗口
pub fn topmost_visible_external_app_window(self_pid: u32) -> Option<HWND> {
    struct Ctx {
        self_pid: u32,
        topmost: Option<HWND>,
    }
    let mut ctx = Ctx {
        self_pid,
        topmost: None,
    };
    unsafe extern "system" fn cb(h: HWND, lparam: LPARAM) -> BOOL {
        catch_ffi(BOOL(1), || {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            if is_effective_app_hwnd(h, ctx.self_pid, true) {
                ctx.topmost = Some(h);
                return BOOL(0);
            }
            BOOL(1)
        })
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.topmost
}

/// 获取用户视觉上的“有效前台应用窗口”：
/// 若 `GetForegroundWindow()` 卡在桌面、任务栏、`XamlExplorerHostIslandWindow_WASDK` 等
/// 系统壳层/0×0 过渡窗口或本程序窗口上，则回退为 Z-Order 最顶层的可见普通外部应用窗口。
pub fn effective_foreground_app_window(self_pid: u32) -> Option<HWND> {
    unsafe {
        let fg = GetForegroundWindow();
        if is_effective_app_hwnd(fg, self_pid, false) {
            return Some(fg);
        }
    }
    topmost_visible_external_app_window(self_pid)
}

pub fn is_desktop_foreground() -> bool {
    !foreground_desktop_host().0.is_null()
}

/// RAII 线程输入队列挂载守卫：离开作用域时自动解绑，跳过 0 或本线程自身，避免死锁与状态残留。
pub struct AttachThreadInputGuard {
    cur_tid: u32,
    target_tid: u32,
}

impl AttachThreadInputGuard {
    /// # Safety
    /// 调用方须确保 `target_tid` 为有效窗口所属线程 ID，并在完成激活/焦点操作后尽快释放守卫。
    pub unsafe fn attach(target_tid: u32) -> Option<Self> {
        let cur_tid = GetCurrentThreadId();
        if target_tid == 0 || target_tid == cur_tid {
            return None;
        }
        if AttachThreadInput(cur_tid, target_tid, true).as_bool() {
            Some(Self { cur_tid, target_tid })
        } else {
            None
        }
    }
}

impl Drop for AttachThreadInputGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AttachThreadInput(self.cur_tid, self.target_tid, false);
        }
    }
}

/// 纯逻辑：计算临时挂载输入队列所需的唯一目标线程 ID（过滤 0、当前线程及重复项）。
pub fn compute_attach_thread_ids(cur_tid: u32, fg_tid: u32, target_tid: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(2);
    for tid in [fg_tid, target_tid] {
        if tid != 0 && tid != cur_tid && !out.contains(&tid) {
            out.push(tid);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raising_window_flag_is_scoped_and_reentrant_safe() {
        let fake_hwnd = HWND(0x123456 as *mut c_void);
        assert!(!is_window_raising(fake_hwnd));
        RAISING_HWND.with(|c| c.set(fake_hwnd.0 as isize));
        assert!(is_window_raising(fake_hwnd));
        assert!(!is_window_raising(HWND(0x654321 as *mut c_void)));
        RAISING_HWND.with(|c| c.set(0));
        assert!(!is_window_raising(fake_hwnd));
    }

    #[test]
    fn shell_overlay_filter_catches_win11_wasdk_island_and_keeps_regular_apps() {
        assert!(is_shell_overlay_class("XamlExplorerHostIslandWindow_WASDK"));
        assert!(is_shell_overlay_class("XamlExplorerHostIslandWindow"));
        assert!(is_shell_overlay_class("Shell_TrayWnd"));
        assert!(is_shell_overlay_class("Progman"));
        assert!(!is_shell_overlay_class("Chrome_WidgetWin_1"));
        assert!(!is_shell_overlay_class("CabinetWClass"));
    }

    #[test]
    fn wallpaper_host_dimensions_exclude_hidden_and_tiny_workerw_helpers() {
        assert!(is_wallpaper_host_dimensions(true, 1920, 1080));
        assert!(is_wallpaper_host_dimensions(true, 1536, 960));
        assert!(!is_wallpaper_host_dimensions(false, 1920, 1080));
        assert!(!is_wallpaper_host_dimensions(false, 131, 36));
        assert!(!is_wallpaper_host_dimensions(true, 131, 36));
    }

    #[test]
    fn place_windows_in_z_chain_anchors_below_target_and_preserves_order() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GW_HWNDNEXT, WS_POPUP,
        };

        let cls = to_wide("STATIC");
        let empty = to_wide("");
        unsafe {
            let mk = || {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(empty.as_ptr()),
                    WS_POPUP,
                    -32000,
                    -32000,
                    16,
                    16,
                    None,
                    None,
                    None,
                    None,
                )
                .expect("create dummy popup")
            };
            let anchor = mk();
            let w0 = mk();
            let w1 = mk();
            let w2 = mk();

            // 故意先将 w0/w1/w2 乱序抬到 anchor 之前
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let _ = SetWindowPos(w2, HWND_TOP, 0, 0, 0, 0, flags);
            let _ = SetWindowPos(w1, HWND_TOP, 0, 0, 0, 0, flags);
            let _ = SetWindowPos(w0, HWND_TOP, 0, 0, 0, 0, flags);

            place_windows_in_z_chain(&[w0, w1, w2], anchor);

            // 沿 GW_HWNDNEXT 从 anchor 向下遍历，必须严格按 anchor -> w0 -> w1 -> w2 出现
            let mut order = Vec::new();
            let mut cur = anchor;
            for _ in 0..256 {
                if cur == anchor || cur == w0 || cur == w1 || cur == w2 {
                    order.push(cur);
                    if order.len() == 4 {
                        break;
                    }
                }
                match GetWindow(cur, GW_HWNDNEXT) {
                    Ok(next) if !next.0.is_null() => cur = next,
                    _ => break,
                }
            }

            let _ = DestroyWindow(w2);
            let _ = DestroyWindow(w1);
            let _ = DestroyWindow(w0);
            let _ = DestroyWindow(anchor);

            assert_eq!(order, vec![anchor, w0, w1, w2]);
        }
    }

    #[test]
    fn compute_attach_thread_ids_filters_zero_self_and_duplicates() {
        assert_eq!(compute_attach_thread_ids(10, 0, 0), Vec::<u32>::new());
        assert_eq!(compute_attach_thread_ids(10, 10, 10), Vec::<u32>::new());
        assert_eq!(compute_attach_thread_ids(10, 20, 20), vec![20]);
        assert_eq!(compute_attach_thread_ids(10, 20, 30), vec![20, 30]);
        assert_eq!(compute_attach_thread_ids(10, 10, 30), vec![30]);
        assert_eq!(compute_attach_thread_ids(10, 20, 0), vec![20]);
    }
}
