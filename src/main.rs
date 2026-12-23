#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_msg;
mod clock;
mod config;
mod d2d;
mod desktop_box;
mod dock;
mod free_icon;
mod guide;
mod icon;
mod organizer;
mod shell_ops;
mod tracker;
mod tray;
mod ui;
mod util;
mod watcher;
mod win32;
mod win32_raii;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, HPOWERNOTIFY,
    POWERBROADCAST_SETTING,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetAncestor,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect, KillTimer, MessageBoxW,
    PostMessageW, PostQuitMessage, SetTimer, TranslateMessage, WindowFromPoint,
    DEVICE_NOTIFY_WINDOW_HANDLE, GA_ROOT, HWND_TOP, MB_ICONERROR, MB_OK, MSG,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
    SPI_SETLOGICALDPIOVERRIDE, SPI_SETNONCLIENTMETRICS, SPI_SETWORKAREA, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER,
    WM_WTSSESSION_CHANGE, WINDOW_EX_STYLE, WINDOW_STYLE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::app_msg::{
    TIMER_DEBOUNCE_CONFIG_SAVE, TIMER_DEBOUNCE_FOLDERS, TIMER_DEBOUNCE_WINDOWS,
    TIMER_FULLSCREEN_WATCH, TIMER_HEADER_TIP_DELAY, TIMER_IDLE_TRIM, TIMER_PRUNE_GRACE,
    TIMER_SELECTION_WATCH, TIMER_TASKBAR_POLL, TIMER_TRAY_RETRY, TIMER_ZORDER_RECHECK,
    TIMER_ZORDER_RECHECK_LATE, WM_APP_ASYNC_DROP_DONE, WM_APP_ASYNC_PASTE_DONE,
    WM_APP_CONFIG_SAVE_RESULT, WM_APP_FOLDER_CHANGED, WM_APP_GPU_RECOVER,
    WM_APP_NEW_DESKTOP_GROUP, WM_APP_NEW_FOLDER_BOX, WM_APP_NEW_SHORTCUT_BOX,
    WM_APP_ORGANIZE_DESKTOP, WM_APP_RAISE_BOXES, WM_APP_RESTORE_LAYOUT, WM_APP_SAVE_LAYOUT,
    WM_APP_SINK_BOXES, WM_APP_TASKBAR_MOVED, WM_APP_TOGGLE_CLOCK, WM_APP_TRAY,
    WM_APP_WAKE_INSTANCE, WM_APP_WINDOWS_CHANGED,
};
use crate::clock::DesktopClockWindow;
use crate::config::{
    config_dir, format_current_local_timestamp, is_recycle_bin_target, AppConfig,
    AsyncConfigSaveReport, AsyncConfigSaver, BoxAccent, BoxMode, ClockConfig, DesktopBoxConfig,
    DockPositionMode, FreeIconConfig, LayoutSnapshot, ShortcutEntry, SortBy, ViewMode,
    MAX_BOXES_COUNT, MAX_FREE_ICONS_COUNT, RECYCLE_BIN_ICON_ID, RECYCLE_BIN_TARGET,
};
use crate::d2d::{GpuContext, Rgba};
use crate::desktop_box::{
    insert_manual_order_at, start_inline_rename_in_box, AsyncDropResult, AsyncPasteResult,
    DesktopBoxWindow,
};
use crate::dock::DockWindow;
use crate::free_icon::{
    DragGhostOverlay, FreeDesktopIconWindow, FREE_ICON_H_DIP, FREE_ICON_W_DIP,
};
use crate::guide::AlignGuideOverlay;
use crate::icon::IconPool;
use crate::organizer::{
    clear_organized_boxes, desktop_dirs, has_organized_boxes, organize_desktop_virtual,
    path_entry_exists_or_volume_offline, prune_missing_desktop_group_items,
    prune_missing_desktop_group_items_with_grace,
};
use crate::shell_ops::clear_clipboard;
use crate::tracker::WindowTracker;
use crate::tray::{register_taskbar_created_msg, show_tray_menu, TrayAction, TrayIcon};
use crate::ui::overlay::LazyOverlayWindow;
use crate::ui::text_input::prompt_text_dialog;
use crate::util::{
    display_name_for_entry, display_name_from_path, is_ignored_desktop_file, normalize_path,
};
use crate::watcher::{FolderWatcher, DESKTOP_WATCHER_TAG};
use crate::win32::{
    confirm_dialog, detect_legacy_autostart_target, enable_dark_menus, get_window_dpi, info_dialog,
    inspect_desktop_layer_z_order, invalidate_taskbar_auto_hide_cache, is_autostart_enabled,
    is_desktop_foreground, is_desktop_icons_visible, is_fullscreen_exclusive_active,
    is_taskbar_auto_hide_enabled, pick_folder_dialog, place_windows_in_z_chain,
    primary_monitor_and_dock_bottom, resolve_aumid_to_installed_exe, resolve_effective_exe,
    resolve_windowsapps_aumid_and_exe, restore_desktop_icons_with_retry, scale_f32, scale_i32,
    set_autostart, set_desktop_icons_visible, set_desktop_icons_visible_fast, shell_open, to_wide,
    unscale_i32,
};
use crate::win32_raii::{catch_wndproc, register_window_class, OleGuard, OwnedHandle};

const COORD_CLASS_NAME: &str = "RustDeskCoordinatorClass";
const HEADER_TIP_CLASS_NAME: &str = "RustDeskHeaderTooltipClass";

pub const SELECTION_AUTO_CLEAR_MS: u64 = 5_000;
const SELECTION_WATCH_POLL_MS: u32 = 35;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static TRAY_RETRY_COUNT: AtomicU32 = AtomicU32::new(0);
static HID_NATIVE_ICONS: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn unhandled_exception_guard(_info: *const EXCEPTION_POINTERS) -> i32 {
    if HID_NATIVE_ICONS.load(Ordering::Acquire) {
        set_desktop_icons_visible_fast(true);
    }
    EXCEPTION_CONTINUE_SEARCH
}

fn install_crash_recovery_hooks() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if HID_NATIVE_ICONS.load(Ordering::Acquire) {
            set_desktop_icons_visible_fast(true);
        }
        prev(info);
    }));
    unsafe {
        SetUnhandledExceptionFilter(Some(unhandled_exception_guard));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionPollOutcome {
    Keep,
    Clear,
}

#[derive(Debug, Default)]
struct SelectionWatch {
    owner_hwnds: HashSet<isize>,
    last_activity: Option<Instant>,
    fg_at_select: isize,
    pause_depth: u32,
    prev_mouse_down: bool,
    timer_running: bool,
}

impl SelectionWatch {
    fn arm(&mut self, owner_hwnd: isize, now: Instant, fg_hwnd: isize, mouse_down_now: bool) {
        self.owner_hwnds.clear();
        self.owner_hwnds.insert(owner_hwnd);
        self.last_activity = Some(now);
        self.fg_at_select = fg_hwnd;
        self.prev_mouse_down = mouse_down_now;
    }

    fn add_owner(&mut self, owner_hwnd: isize, now: Instant, fg_hwnd: isize, mouse_down_now: bool) {
        self.owner_hwnds.insert(owner_hwnd);
        self.last_activity = Some(now);
        self.fg_at_select = fg_hwnd;
        self.prev_mouse_down = mouse_down_now;
    }

    fn remove_owner(&mut self, owner_hwnd: isize) {
        self.owner_hwnds.remove(&owner_hwnd);
        if self.owner_hwnds.is_empty() {
            self.disarm();
        }
    }

    fn touch(&mut self, now: Instant, fg_hwnd: isize, mouse_down_now: bool) {
        if !self.owner_hwnds.is_empty() {
            self.last_activity = Some(now);
            self.fg_at_select = fg_hwnd;
            self.prev_mouse_down = mouse_down_now;
        }
    }

    fn disarm(&mut self) {
        self.owner_hwnds.clear();
        self.last_activity = None;
        self.fg_at_select = 0;
        self.prev_mouse_down = false;
    }

    fn pause(&mut self) {
        self.pause_depth = self.pause_depth.saturating_add(1);
    }

    fn resume(&mut self, now: Instant, fg_hwnd: isize, mouse_down_now: bool) {
        self.pause_depth = self.pause_depth.saturating_sub(1);
        if self.pause_depth == 0 && !self.owner_hwnds.is_empty() {
            self.last_activity = Some(now);
            self.fg_at_select = fg_hwnd;
            self.prev_mouse_down = mouse_down_now;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_poll(
        &mut self,
        now: Instant,
        is_busy: bool,
        mouse_down_now: bool,
        pressed_since_last: bool,
        cursor_inside_owner: bool,
        fg_hwnd: isize,
    ) -> SelectionPollOutcome {
        if self.owner_hwnds.is_empty() {
            return SelectionPollOutcome::Keep;
        }
        if self.pause_depth > 0 || is_busy {
            self.last_activity = Some(now);
            self.fg_at_select = fg_hwnd;
            self.prev_mouse_down = mouse_down_now;
            return SelectionPollOutcome::Keep;
        }

        let fresh_click = (mouse_down_now && !self.prev_mouse_down)
            || (!self.prev_mouse_down && pressed_since_last);
        self.prev_mouse_down = mouse_down_now;
        if fresh_click && !cursor_inside_owner {
            return SelectionPollOutcome::Clear;
        }

        if fg_hwnd != 0 && fg_hwnd != self.fg_at_select && !self.owner_hwnds.contains(&fg_hwnd) {
            return SelectionPollOutcome::Clear;
        }

        if let Some(since) = self.last_activity {
            if now.saturating_duration_since(since)
                >= Duration::from_millis(SELECTION_AUTO_CLEAR_MS)
            {
                return SelectionPollOutcome::Clear;
            }
        }

        SelectionPollOutcome::Keep
    }
}

/// 单实例共享的格子标题栏延时提示浮层（400ms 悬停触发，静止期 0 显存）
struct PendingHeaderTip {
    owner_hwnd: HWND,
    text: &'static str,
    anchor_rect: RECT,
    dpi: f32,
}

struct HeaderTooltip {
    overlay: LazyOverlayWindow,
    fmt: Option<IDWriteTextFormat>,
    last_dpi: f32,
    pending: Option<PendingHeaderTip>,
}

impl HeaderTooltip {
    fn create() -> Result<Self, String> {
        Ok(Self {
            overlay: LazyOverlayWindow::create(HEADER_TIP_CLASS_NAME, "HeaderTip")?,
            fmt: None,
            last_dpi: 0.0,
            pending: None,
        })
    }

    fn clear(&mut self, coord_hwnd: HWND) {
        if self.pending.take().is_some() {
            unsafe {
                let _ = KillTimer(coord_hwnd, TIMER_HEADER_TIP_DELAY);
            }
        }
        self.overlay.hide();
    }

    fn schedule(
        &mut self,
        coord_hwnd: HWND,
        owner_hwnd: HWND,
        text: &'static str,
        anchor_rect: RECT,
        dpi: f32,
    ) {
        self.overlay.hide();
        self.pending = Some(PendingHeaderTip {
            owner_hwnd,
            text,
            anchor_rect,
            dpi,
        });
        unsafe {
            SetTimer(coord_hwnd, TIMER_HEADER_TIP_DELAY, 400, None);
        }
    }

    fn show_pending(&mut self, gpu: &GpuContext, fullscreen_paused: bool) {
        let Some(p) = self.pending.take() else {
            return;
        };
        if fullscreen_paused {
            return;
        }
        let mut cur = POINT::default();
        unsafe {
            if GetCursorPos(&mut cur).is_err() {
                return;
            }
        }
        if cur.x < p.anchor_rect.left
            || cur.x > p.anchor_rect.right
            || cur.y < p.anchor_rect.top
            || cur.y > p.anchor_rect.bottom
        {
            return;
        }
        // 核验鼠标下方可见最顶层窗口仍为原格子本身，避免被其它应用或菜单盖住后仍穿透弹 TOPMOST Tooltip
        let under_root = unsafe {
            let w = WindowFromPoint(cur);
            if w.0.is_null() {
                w
            } else {
                let r = GetAncestor(w, GA_ROOT);
                if r.0.is_null() { w } else { r }
            }
        };
        if under_root != p.owner_hwnd {
            return;
        }
        if (self.last_dpi - p.dpi).abs() > 0.5 || self.fmt.is_none() {
            self.fmt = gpu
                .create_text_format(scale_f32(11.5, p.dpi), false, true, true, false)
                .ok();
            self.last_dpi = p.dpi;
        }
        let Some(fmt) = self.fmt.as_ref() else {
            return;
        };
        let max_w = scale_f32(220.0, p.dpi);
        let pad_x = scale_f32(9.0, p.dpi);
        let measured = gpu.measure_text_width(p.text, fmt, max_w);
        let w = (measured + pad_x * 2.0).ceil().max(scale_f32(48.0, p.dpi)) as i32;
        let h = scale_i32(24, p.dpi);
        let (rc_mon, _) = primary_monitor_and_dock_bottom();
        let cx = (p.anchor_rect.left + p.anchor_rect.right) / 2;
        let x = (cx - w / 2).clamp(rc_mon.left + 6, rc_mon.right - w - 6);
        let y = (p.anchor_rect.top - h - scale_i32(6, p.dpi)).max(rc_mon.top + 6);

        self.overlay
            .show_and_draw(gpu, x, y, w as u32, h as u32, |canvas| {
                canvas.draw_glass_panel(
                    w as f32,
                    h as f32,
                    p.dpi,
                    Rgba::new(0.13, 0.16, 0.21, 0.88),
                    Rgba::new(0.08, 0.10, 0.14, 0.94),
                );
                canvas.draw_text(
                    p.text,
                    fmt,
                    D2D_RECT_F {
                        left: pad_x * 0.5,
                        top: 0.0,
                        right: w as f32 - pad_x * 0.5,
                        bottom: h as f32,
                    },
                    Rgba::new(0.96, 0.97, 1.0, 0.98),
                );
            });
    }

    fn release_surface_if_hidden(&mut self) -> bool {
        self.overlay.release_surface_if_hidden()
    }

    fn release_surface_now(&mut self) {
        self.overlay.release_surface_now();
        self.fmt = None;
        self.last_dpi = 0.0;
    }
}

/// 归一化 Dock 固定目标：
/// - 凡位于 `WindowsApps` 下的带版本号 MSIX 路径，自动转为版本无关的 `shell:AppsFolder\<AUMID>` 并记录当前最新 exe；
/// - 凡已是 `shell:AppsFolder\<AUMID>` 的目标，自动刷新 `resolved_exe` 为当前最新版本物理路径（用于图标与匹配双保险）。
pub fn normalize_dock_pin_target(
    target: String,
    resolved_exe: Option<String>,
) -> (String, Option<String>) {
    let trimmed = target.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("shell:appsfolder\\") {
        let aumid = trimmed["shell:AppsFolder\\".len()..].trim();
        let latest = (!aumid.is_empty())
            .then(|| resolve_aumid_to_installed_exe(aumid))
            .flatten()
            .or(resolved_exe);
        return (trimmed.to_string(), latest);
    }
    if lower.contains("\\windowsapps\\") {
        if let Some((aumid, latest_exe)) = resolve_windowsapps_aumid_and_exe(trimmed) {
            return (format!("shell:AppsFolder\\{}", aumid), latest_exe.or(resolved_exe));
        }
    }
    (target, resolved_exe)
}

/// 启动自愈迁移：将配置中旧版本号的 WindowsApps 固定项升级为版本无关的 `shell:AppsFolder\<AUMID>`，
/// 彻底避免 Microsoft Store 静默升级后旧目录被删导致 Dock 图标消失与无法打开。
fn migrate_windowsapps_pins(cfg: &mut AppConfig) -> bool {
    let mut changed = false;
    for pin in &mut cfg.dock.pinned {
        let (new_target, new_resolved) =
            normalize_dock_pin_target(pin.target.clone(), pin.resolved_exe.clone());
        if new_target != pin.target || new_resolved != pin.resolved_exe {
            pin.target = new_target;
            pin.resolved_exe = new_resolved;
            changed = true;
        }
    }
    changed
}

/// 过滤无关的 WM_SETTINGCHANGE 广播，仅对工作区、任务栏、DPI/字体/主题变更触发重排
fn is_relevant_setting_change(wparam: WPARAM, lparam: LPARAM) -> bool {
    let wp = wparam.0 as u32;
    if wp == SPI_SETWORKAREA.0
        || wp == SPI_SETNONCLIENTMETRICS.0
        || wp == SPI_SETLOGICALDPIOVERRIDE.0
    {
        return true;
    }
    if lparam.0 != 0 {
        let ptr = lparam.0 as *const u16;
        let mut len = 0usize;
        unsafe {
            while len < 64 && *ptr.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let lower = s.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "traysettings"
                    | "immersivecolorset"
                    | "userpreference"
                    | "windows"
                    | "intl"
                    | "workarea"
            ) {
                return true;
            }
        }
    }
    false
}

fn sample_mouse_buttons() -> (bool, bool) {
    unsafe {
        let l = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16;
        let r = GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16;
        let m = GetAsyncKeyState(VK_MBUTTON.0 as i32) as u16;
        let down_now = (l & 0x8000) != 0 || (r & 0x8000) != 0 || (m & 0x8000) != 0;
        let pressed_since = (l & 0x0001) != 0 || (r & 0x0001) != 0 || (m & 0x0001) != 0;
        (down_now, pressed_since)
    }
}

fn is_default_windows_new_item_name(file_name: &str) -> bool {
    let trimmed = file_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let stem = match trimmed.rfind('.') {
        Some(dot) if dot > 0 => &trimmed[..dot],
        _ => trimmed,
    }
    .trim();

    let base = if let Some(open) = stem.rfind('(') {
        let tail = &stem[open..];
        let inner = tail.trim_start_matches('(').trim_end_matches(')');
        if tail.ends_with(')') && !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
            stem[..open].trim()
        } else {
            stem
        }
    } else {
        stem
    };

    const ZH_DEFAULTS: &[&str] = &[
        "新建文件夹",
        "新建 文件夹",
        "新建文本文档",
        "新建 文本文档",
        "新建位图图像",
        "新建 位图图像",
        "新建压缩(zipped)文件夹",
        "新建压缩文件",
        "新建快捷方式",
        "新建 rtf 文档",
        "新建联系人",
        "新建文档",
        "新建演示文稿",
        "新建电子表格",
        "新建 microsoft word 文档",
        "新建 microsoft excel 工作表",
        "新建 microsoft powerpoint 演示文稿",
        "新建 microsoft publisher 文档",
        "新建 microsoft access 数据库",
    ];
    let lower = base.to_ascii_lowercase();
    if ZH_DEFAULTS.contains(&lower.as_str()) {
        return true;
    }

    const EN_DEFAULTS: &[&str] = &[
        "new folder",
        "new text document",
        "new bitmap image",
        "new compressed (zipped) folder",
        "new shortcut",
        "new rich text document",
        "new contact",
        "new microsoft word document",
        "new microsoft excel worksheet",
        "new microsoft powerpoint presentation",
        "new microsoft publisher document",
        "new microsoft access database",
    ];
    EN_DEFAULTS.contains(&lower.as_str())
}

fn detect_desktop_new_item_for_inline_rename(
    prev_known: &HashSet<String>,
    current_paths: &[PathBuf],
    desktop_foreground: bool,
) -> Option<PathBuf> {
    if !desktop_foreground {
        return None;
    }
    let added: Vec<&PathBuf> = current_paths
        .iter()
        .filter(|p| !prev_known.contains(&normalize_path(&p.to_string_lossy())))
        .collect();
    if added.len() != 1 {
        return None;
    }
    let candidate = added[0];
    let fname = candidate.file_name()?.to_str()?;
    if is_default_windows_new_item_name(fname) {
        Some(candidate.clone())
    } else {
        None
    }
}

fn scan_desktop_entry_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in desktop_dirs() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if is_ignored_desktop_file(name) {
                        continue;
                    }
                    out.push(p);
                }
            }
        }
    }
    out
}

#[derive(Debug, Default)]
pub struct ConfigSaveTracker {
    pub dirty: bool,
    pub retries: u8,
    pub last_error: Option<String>,
}

impl ConfigSaveTracker {
    pub fn mark_dirty(&mut self) -> u32 {
        self.dirty = true;
        self.retries = 0;
        300
    }

    /// 立即尝试写入配置；失败时保留 dirty 标记、记录错误并返回下次退避重试间隔（ms）
    pub fn save_now_to_path(
        &mut self,
        cfg: &AppConfig,
        path: &Path,
    ) -> Result<(), (String, Option<u32>)> {
        match cfg.save_to_path(path) {
            Ok(()) => {
                self.dirty = false;
                self.retries = 0;
                self.last_error = None;
                Ok(())
            }
            Err(err) => {
                self.dirty = true;
                self.last_error = Some(err.clone());
                let delay = if self.retries < 5 {
                    self.retries += 1;
                    Some((300u32 << (self.retries - 1).min(4)).min(5000))
                } else {
                    None
                };
                Err((err, delay))
            }
        }
    }

    pub fn flush_if_dirty_to_path(
        &mut self,
        cfg: &AppConfig,
        path: &Path,
    ) -> Result<(), (String, Option<u32>)> {
        if !self.dirty {
            return Ok(());
        }
        self.save_now_to_path(cfg, path)
    }

    pub fn on_async_result(&mut self, res: Result<(), String>) -> Option<u32> {
        match res {
            Ok(()) => {
                self.dirty = false;
                self.retries = 0;
                self.last_error = None;
                None
            }
            Err(err) => {
                self.dirty = true;
                self.last_error = Some(err);
                if self.retries < 5 {
                    self.retries += 1;
                    Some((300u32 << (self.retries - 1).min(4)).min(5000))
                } else {
                    None
                }
            }
        }
    }
}

pub struct AppRuntime {
    pub coord_hwnd: HWND,
    pub gpu: GpuContext,
    pub config: AppConfig,
    pub icons: IconPool,
    pub tracker: WindowTracker,
    pub dock: DockWindow,
    pub clock: DesktopClockWindow,
    pub boxes: Vec<DesktopBoxWindow>,
    pub free_icons: Vec<FreeDesktopIconWindow>,
    pub guides: AlignGuideOverlay,
    pub drag_ghost: DragGhostOverlay,
    header_tip: HeaderTooltip,
    pub saved_layout_at: Option<String>,
    selection_watch: SelectionWatch,
    known_desktop_paths: HashSet<String>,
    pending_folder_tags: HashSet<usize>,
    missing_since: HashMap<String, Instant>,
    config_save: ConfigSaveTracker,
    config_saver: AsyncConfigSaver,
    latest_async_save_gen: u64,
    pending_windows_full: bool,
    power_notify: Option<HPOWERNOTIFY>,
    gpu_recovering: bool,
    taskbar_poll_active: bool,
    session_paused: bool,
    fullscreen_paused: bool,
    boxes_elevated: bool,
    pub boxes_visible: bool,
    pub _desktop_watchers: Vec<FolderWatcher>,
    pub tray: TrayIcon,
}

impl AppRuntime {
    pub fn find_box_and_config_indices(&self, hwnd: HWND) -> Option<(usize, usize)> {
        let bx_idx = self.boxes.iter().position(|b| b.hwnd == hwnd)?;
        let id = self.boxes[bx_idx].id.as_str();
        let cfg_idx = self.config.boxes.iter().position(|c| c.id == id)?;
        Some((bx_idx, cfg_idx))
    }

    pub fn mark_config_dirty(&mut self) {
        let delay = self.config_save.mark_dirty();
        unsafe {
            SetTimer(self.coord_hwnd, TIMER_DEBOUNCE_CONFIG_SAVE, delay, None);
        }
    }

    /// 常规防抖触发：将配置快照投递到后台单线程顺序落盘，0 阻塞主线程 UI
    pub fn enqueue_async_config_save(&mut self) {
        unsafe {
            let _ = KillTimer(self.coord_hwnd, TIMER_DEBOUNCE_CONFIG_SAVE);
        }
        if !self.config_save.dirty {
            return;
        }
        let path = crate::config::config_path();
        self.latest_async_save_gen = self.config_saver.enqueue(path, self.config.clone());
    }

    pub fn on_async_config_save_report(&mut self, report: AsyncConfigSaveReport) {
        // 丢弃已被后续更新或同步保存取代的旧世代回执
        if report.seq != self.latest_async_save_gen {
            return;
        }
        if let Some(retry_ms) = self.config_save.on_async_result(report.result) {
            unsafe {
                SetTimer(self.coord_hwnd, TIMER_DEBOUNCE_CONFIG_SAVE, retry_ms, None);
            }
        }
    }

    /// 统一立即同步保存入口：先取消未执行异步写盘任务，同步原子落盘并刷新世代号
    pub fn save_config_now(&mut self) -> Result<(), String> {
        unsafe {
            let _ = KillTimer(self.coord_hwnd, TIMER_DEBOUNCE_CONFIG_SAVE);
        }
        self.config_saver.cancel_pending();
        self.latest_async_save_gen = self.latest_async_save_gen.wrapping_add(1);
        let path = crate::config::config_path();
        match self.config_save.save_now_to_path(&self.config, &path) {
            Ok(()) => Ok(()),
            Err((err, delay)) => {
                if let Some(ms) = delay {
                    unsafe {
                        SetTimer(self.coord_hwnd, TIMER_DEBOUNCE_CONFIG_SAVE, ms, None);
                    }
                }
                Err(err)
            }
        }
    }

    /// 仅在磁盘写入成功后清除 `dirty`；失败时保留标记并按退避重设有限重试定时器
    pub fn flush_config_if_dirty(&mut self) -> bool {
        if !self.config_save.dirty {
            return true;
        }
        self.save_config_now().is_ok()
    }

    pub fn last_config_save_error(&self) -> Option<&str> {
        self.config_save.last_error.as_deref()
    }

    /// 仅在自动隐藏任务栏 + 跟随任务栏模式 + Dock 可见 + 非全屏非锁屏时启用 180ms 巡检
    pub fn sync_taskbar_poll_timer(&mut self) {
        let want = is_taskbar_auto_hide_enabled()
            && !self.session_paused
            && !self.fullscreen_paused
            && self.dock.is_visible()
            && self.config.dock.position_mode == DockPositionMode::FollowTaskbar;
        if want == self.taskbar_poll_active {
            return;
        }
        self.taskbar_poll_active = want;
        unsafe {
            if want {
                SetTimer(self.coord_hwnd, TIMER_TASKBAR_POLL, 180, None);
            } else {
                let _ = KillTimer(self.coord_hwnd, TIMER_TASKBAR_POLL);
            }
        }
    }

    /// 全屏独占/无边框全屏统一联动：同步暂停时钟、退让 Dock、停任务栏轮询，并开启低频退出兜底监测
    pub fn sync_fullscreen_pause(&mut self) {
        if self.session_paused {
            return;
        }
        let fs = is_fullscreen_exclusive_active();
        if fs == self.fullscreen_paused {
            return;
        }
        self.fullscreen_paused = fs;
        self.clock
            .set_paused(&self.gpu, &self.config.clock, self.session_paused || fs);
        self.dock.set_fullscreen_active(&self.gpu, fs, &self.config);
        self.sync_taskbar_poll_timer();
        unsafe {
            if fs {
                self.clear_header_tooltip();
                SetTimer(self.coord_hwnd, TIMER_FULLSCREEN_WATCH, 2000, None);
            } else {
                let _ = KillTimer(self.coord_hwnd, TIMER_FULLSCREEN_WATCH);
            }
        }
        if !fs {
            // 退出全屏后补刷全屏期间延后重绘的脏格子并修复桌面层 Z 序
            for bx in &mut self.boxes {
                if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                    bx.flush_dirty_if_visible(&self.gpu, &mut self.icons, bcfg, &self.config);
                }
            }
            self.sync_desktop_layer_z_order(true);
            self.schedule_zorder_recheck();
        }
    }

    fn set_session_paused(&mut self, paused: bool) {
        if self.session_paused == paused {
            return;
        }
        self.session_paused = paused;
        if paused {
            self.clear_header_tooltip();
            self.dock.on_session_pause();
            self.clock
                .set_paused(&self.gpu, &self.config.clock, true);
            unsafe {
                let _ = KillTimer(self.coord_hwnd, TIMER_FULLSCREEN_WATCH);
            }
            self.sync_taskbar_poll_timer();
        } else {
            self.gpu.check_device_health();
            self.tracker.ensure_taskbar_hook_alive();
            self.fullscreen_paused = false;
            self.clock
                .set_paused(&self.gpu, &self.config.clock, false);
            self.clock.force_refresh(&self.gpu, &self.config.clock);
            self.sync_fullscreen_pause();
            self.sync_taskbar_poll_timer();
            self.dock
                .on_dpi_or_display_change(&self.gpu, &mut self.icons, &self.config);
            self.refresh_dock_windows();
            self.refresh_all_boxes();
            self.sync_desktop_layer_z_order(true);
            self.schedule_zorder_recheck();
        }
    }

    /// 显卡驱动重置 (TDR) / 睡眠唤醒后自动重建 D3D11/D2D/DComp 上下文与全部可见表面
    pub fn recover_gpu_device(&mut self) {
        if self.gpu_recovering {
            return;
        }
        self.gpu_recovering = true;
        self.clear_header_tooltip();
        self.dock.release_surfaces_for_gpu_reset();
        self.clock.release_surface_for_gpu_reset();
        for bx in &mut self.boxes {
            bx.release_surface_for_gpu_reset();
        }
        for fi in &mut self.free_icons {
            fi.release_surface_for_gpu_reset();
        }
        self.guides.release_surface_now();
        self.drag_ghost.release_surface_now();
        self.header_tip.release_surface_now();
        self.icons.clear();

        match GpuContext::new() {
            Ok(new_gpu) => {
                new_gpu.set_notify_hwnd(self.coord_hwnd);
                self.gpu = new_gpu;
                self.dock
                    .recreate_after_gpu_reset(&self.gpu, &mut self.icons, &self.config);
                self.clock
                    .recreate_after_gpu_reset(&self.gpu, &self.config.clock);
                for bx in &mut self.boxes {
                    if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                        bx.recreate_after_gpu_reset(&self.gpu, &mut self.icons, bcfg);
                    }
                }
                for fi in &mut self.free_icons {
                    fi.recreate_after_gpu_reset(&self.gpu, &mut self.icons);
                }
                self.sync_desktop_layer_z_order(true);
                self.schedule_idle_trim();
            }
            Err(_) => {
                // 驱动尚未就绪，延迟 1s 后由下次事件或空闲期再探活
                self.gpu.mark_device_lost();
            }
        }
        self.gpu_recovering = false;
    }

    pub fn schedule_header_tooltip(
        &mut self,
        owner_hwnd: HWND,
        text: &'static str,
        anchor_rect: RECT,
        dpi: f32,
    ) {
        self.header_tip
            .schedule(self.coord_hwnd, owner_hwnd, text, anchor_rect, dpi);
    }

    pub fn clear_header_tooltip(&mut self) {
        self.header_tip.clear(self.coord_hwnd);
    }

    pub fn wallpaper_ignore_hwnds(&self, extra: &[HWND]) -> Vec<HWND> {
        let mut out = Vec::with_capacity(self.free_icons.len() + extra.len() + 4);
        out.push(self.drag_ghost.hwnd());
        out.extend_from_slice(&self.guides.hwnds());
        out.push(self.header_tip.overlay.hwnd());
        if self.clock.is_visible() {
            out.push(self.clock.hwnd);
        }
        for fi in &self.free_icons {
            out.push(fi.hwnd);
        }
        out.extend_from_slice(extra);
        out
    }

    pub fn clear_all_box_drop_indicators(&mut self) {
        for bx in &mut self.boxes {
            if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                bx.set_drop_indicator(&self.gpu, &mut self.icons, bcfg, None);
            }
        }
    }

    fn stop_selection_watch_timer(&mut self) {
        if self.selection_watch.timer_running {
            unsafe {
                let _ = KillTimer(self.coord_hwnd, TIMER_SELECTION_WATCH);
            }
            self.selection_watch.timer_running = false;
        }
    }

    fn start_selection_watch_timer(&mut self) {
        if !self.selection_watch.timer_running {
            unsafe {
                SetTimer(
                    self.coord_hwnd,
                    TIMER_SELECTION_WATCH,
                    SELECTION_WATCH_POLL_MS,
                    None,
                );
            }
            self.selection_watch.timer_running = true;
        }
    }

    pub fn has_any_selection(&self) -> bool {
        self.boxes.iter().any(|b| b.has_selection())
            || self.free_icons.iter().any(|f| f.is_selected())
    }

    fn is_any_selection_busy(&self) -> bool {
        self.boxes.iter().any(|b| b.is_dragging())
            || self.free_icons.iter().any(|f| f.is_dragging())
    }

    pub fn clear_all_selections_except(&mut self, keep_hwnd: Option<HWND>) {
        for bx in &mut self.boxes {
            if keep_hwnd == Some(bx.hwnd) {
                continue;
            }
            if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                bx.clear_selection(&self.gpu, &mut self.icons, bcfg);
            }
        }
        for fi in &mut self.free_icons {
            if keep_hwnd == Some(fi.hwnd) {
                continue;
            }
            fi.set_selected(&self.gpu, false);
        }
        if keep_hwnd.is_none() || !self.has_any_selection() {
            self.selection_watch.disarm();
            self.stop_selection_watch_timer();
        }
    }

    pub fn note_selection_activity(&mut self, owner_hwnd: HWND) {
        self.note_selection_activity_mode(owner_hwnd, false);
    }

    pub fn note_selection_activity_mode(&mut self, owner_hwnd: HWND, additive: bool) {
        let (down_now, _) = sample_mouse_buttons();
        let fg = unsafe { GetForegroundWindow().0 as isize };
        if additive {
            self.selection_watch
                .add_owner(owner_hwnd.0 as isize, Instant::now(), fg, down_now);
        } else {
            self.selection_watch
                .arm(owner_hwnd.0 as isize, Instant::now(), fg, down_now);
        }
        self.start_selection_watch_timer();
    }

    pub fn remove_selection_owner(&mut self, owner_hwnd: HWND) {
        self.selection_watch.remove_owner(owner_hwnd.0 as isize);
        self.sync_selection_watch();
    }

    /// 跨格子与自由图标收集全部选中条目：`(source_box_id_opt, BoxEntry)`
    pub fn collect_all_selected_items(&self) -> Vec<(Option<String>, crate::desktop_box::BoxEntry)> {
        let mut out = Vec::new();
        for bx in &self.boxes {
            if !bx.is_visible() {
                continue;
            }
            for e in bx.selected_entries() {
                out.push((Some(bx.id.clone()), e));
            }
        }
        for fi in &self.free_icons {
            if fi.is_selected() && fi.is_visible() && !fi.is_recycle_bin() {
                out.push((None, fi.to_box_entry()));
            }
        }
        out
    }

    /// 跨格子与自由图标收集去重后的选中路径列表（保持展示顺序）
    pub fn collect_all_selected_paths(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (_, e) in self.collect_all_selected_items() {
            if seen.insert(e.norm_target.clone()) {
                out.push(e.target);
            }
        }
        out
    }

    pub fn remove_shortcut_items_from_boxes(
        &mut self,
        source_pairs: &[(String, String)],
        dest_box_id: Option<&str>,
    ) {
        let mut changed = false;
        for (src_id, target_norm) in source_pairs {
            if dest_box_id == Some(src_id.as_str()) {
                continue;
            }
            if let Some(bcfg) = self.config.boxes.iter_mut().find(|b| b.id == *src_id) {
                if bcfg.mode == BoxMode::Shortcuts {
                    let before = bcfg.items.len();
                    bcfg.items
                        .retain(|it| normalize_path(&it.target) != *target_norm);
                    if bcfg.items.len() != before {
                        changed = true;
                    }
                }
            }
        }
        if changed {
            let _ = self.save_config_now();
            self.refresh_all_boxes();
        }
    }

    pub fn is_point_in_any_selectable_window(&self, pt: POINT) -> bool {
        if self.boxes_visible {
            for bx in &self.boxes {
                let mut r = RECT::default();
                if unsafe { GetWindowRect(bx.hwnd, &mut r) }.is_ok()
                    && pt.x >= r.left
                    && pt.x <= r.right
                    && pt.y >= r.top
                    && pt.y <= r.bottom
                {
                    return true;
                }
            }
            for fi in &self.free_icons {
                if !fi.is_visible() {
                    continue;
                }
                let mut r = RECT::default();
                if unsafe { GetWindowRect(fi.hwnd, &mut r) }.is_ok()
                    && pt.x >= r.left
                    && pt.x <= r.right
                    && pt.y >= r.top
                    && pt.y <= r.bottom
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn touch_selection_activity(&mut self) {
        if self.has_any_selection() {
            let (down_now, _) = sample_mouse_buttons();
            let fg = unsafe { GetForegroundWindow().0 as isize };
            self.selection_watch.touch(Instant::now(), fg, down_now);
            self.start_selection_watch_timer();
        } else {
            self.selection_watch.disarm();
            self.stop_selection_watch_timer();
        }
    }

    pub fn sync_selection_watch(&mut self) {
        if !self.has_any_selection() {
            self.selection_watch.disarm();
            self.stop_selection_watch_timer();
        }
    }

    pub fn pause_selection_watch(&mut self) {
        self.selection_watch.pause();
        // 菜单/重命名/弹窗暂停期间停掉 35ms 巡检定时器，消除后台无意义定时唤醒
        self.stop_selection_watch_timer();
    }

    pub fn resume_selection_watch(&mut self, clear_selection: bool) {
        let (down_now, _) = sample_mouse_buttons();
        let fg = unsafe { GetForegroundWindow().0 as isize };
        self.selection_watch.resume(Instant::now(), fg, down_now);
        if clear_selection {
            self.clear_all_selections_except(None);
        } else if self.has_any_selection() && self.selection_watch.pause_depth == 0 {
            self.start_selection_watch_timer();
        } else {
            self.sync_selection_watch();
        }
    }

    fn on_selection_watch_tick(&mut self) {
        if !self.has_any_selection() {
            self.selection_watch.disarm();
            self.stop_selection_watch_timer();
            return;
        }
        if self.selection_watch.owner_hwnds.is_empty() {
            self.clear_all_selections_except(None);
            return;
        }
        let (down_now, pressed_since) = sample_mouse_buttons();
        let fg = unsafe { GetForegroundWindow().0 as isize };
        let mut cur = POINT::default();
        let has_cur = unsafe { GetCursorPos(&mut cur).is_ok() };
        let ctrl_down = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 };
        let mut cursor_inside_owner = false;
        if has_cur {
            for &raw in &self.selection_watch.owner_hwnds {
                let owner_hwnd = HWND(raw as *mut std::ffi::c_void);
                let mut rect = RECT::default();
                if unsafe { GetWindowRect(owner_hwnd, &mut rect) }.is_ok()
                    && cur.x >= rect.left
                    && cur.x <= rect.right
                    && cur.y >= rect.top
                    && cur.y <= rect.bottom
                {
                    cursor_inside_owner = true;
                    break;
                }
            }
            // 按住 Ctrl 点击另一格子或自由图标以实现跨格子多选时，不提前清掉现有选区
            if !cursor_inside_owner && ctrl_down && self.is_point_in_any_selectable_window(cur) {
                cursor_inside_owner = true;
            }
        }
        let busy = self.is_any_selection_busy();
        if self.selection_watch.evaluate_poll(
            Instant::now(),
            busy,
            down_now,
            pressed_since,
            cursor_inside_owner,
            fg,
        ) == SelectionPollOutcome::Clear
        {
            self.clear_all_selections_except(None);
        }
    }

    pub fn update_box_drop_indicator_at(
        &mut self,
        cur: POINT,
        exclude_box_idx: Option<usize>,
    ) -> Option<HWND> {
        if !self.boxes_visible {
            self.clear_all_box_drop_indicators();
            return None;
        }
        let mut hit_idx: Option<usize> = None;
        for (i, bx) in self.boxes.iter().enumerate() {
            if exclude_box_idx == Some(i) {
                continue;
            }
            let mut r = RECT::default();
            if unsafe { GetWindowRect(bx.hwnd, &mut r) }.is_ok()
                && cur.x >= r.left
                && cur.x <= r.right
                && cur.y >= r.top
                && cur.y <= r.bottom
            {
                hit_idx = Some(i);
                break;
            }
        }

        let mut hit_hwnd = None;
        for (i, bx) in self.boxes.iter_mut().enumerate() {
            let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) else {
                continue;
            };
            if hit_idx == Some(i) {
                bx.auto_scroll_for_screen_pt(&self.gpu, &mut self.icons, bcfg, cur);
                let slot = bx.compute_drop_insert_slot(cur, bcfg);
                bx.set_drop_indicator(&self.gpu, &mut self.icons, bcfg, Some(slot));
                hit_hwnd = Some(bx.hwnd);
            } else {
                bx.set_drop_indicator(&self.gpu, &mut self.icons, bcfg, None);
            }
        }
        hit_hwnd
    }

    pub fn pin_file_to_dock(&mut self, target: String) {
        let resolved = resolve_effective_exe(&target);
        let (norm_target, norm_resolved) = normalize_dock_pin_target(target, resolved);
        if self
            .config
            .pin_dock_item(None, norm_target, String::new(), norm_resolved)
        {
            let _ = self.save_config_now();
            self.refresh_dock_windows();
        }
    }

    pub fn pin_files_to_dock(&mut self, targets: &[String]) {
        let mut changed = false;
        for target in targets {
            let resolved = resolve_effective_exe(target);
            let (norm_target, norm_resolved) = normalize_dock_pin_target(target.clone(), resolved);
            if self
                .config
                .pin_dock_item(None, norm_target, String::new(), norm_resolved)
            {
                changed = true;
            }
        }
        if changed {
            let _ = self.save_config_now();
            self.refresh_dock_windows();
        }
    }

    pub fn schedule_idle_trim(&self) {
        unsafe {
            SetTimer(self.coord_hwnd, TIMER_IDLE_TRIM, 2800, None);
        }
    }

    pub fn refresh_dock_windows(&mut self) {
        self.refresh_dock_windows_mode(true);
    }

    pub fn refresh_dock_windows_mode(&mut self, full_update: bool) {
        if self.session_paused {
            return;
        }
        if full_update {
            self.sync_fullscreen_pause();
            self.sync_desktop_layer_z_order(false);
        }
        if !full_update && !self.config.dock.show_running_apps {
            return;
        }
        let running = if self.config.dock.show_running_apps {
            self.tracker.snapshot()
        } else {
            Vec::new()
        };
        let changed = self
            .dock
            .sync_items(&self.gpu, &self.config, &running, &mut self.icons);
        if changed && self.dock.is_visible() {
            self.dock.relayout_and_render(&self.gpu, &self.config);
        }
        if full_update {
            self.dock.update_z_order(&self.config);
        }
        self.schedule_idle_trim();
    }

    fn prune_missing_with_grace(&mut self) {
        let (pruned, has_pending) = prune_missing_desktop_group_items_with_grace(
            &mut self.config,
            &mut self.missing_since,
            Instant::now(),
            Duration::from_secs(4),
        );
        if pruned {
            self.mark_config_dirty();
        }
        unsafe {
            if has_pending {
                SetTimer(self.coord_hwnd, TIMER_PRUNE_GRACE, 4100, None);
            } else {
                let _ = KillTimer(self.coord_hwnd, TIMER_PRUNE_GRACE);
            }
        }
    }

    fn free_icon_should_be_visible(&self, fcfg: &FreeIconConfig) -> bool {
        free_icon_should_be_visible(
            self.boxes_visible,
            self.config.show_recycle_bin,
            is_recycle_bin_target(&fcfg.target),
            if is_recycle_bin_target(&fcfg.target) {
                true
            } else {
                path_entry_exists_or_volume_offline(&fcfg.target)
            },
        )
    }

    pub fn ensure_recycle_bin_in_config(&mut self) -> bool {
        if !self.config.show_recycle_bin {
            return false;
        }
        if has_recycle_bin_anywhere(&self.config) {
            return false;
        }
        let (x, y) = compute_default_recycle_bin_pos(&self.config);
        self.config.free_icons.push(FreeIconConfig {
            id: RECYCLE_BIN_ICON_ID.to_string(),
            target: RECYCLE_BIN_TARGET.to_string(),
            x,
            y,
        });
        true
    }

    pub fn refresh_recycle_bin_icon(&mut self) {
        if self.fullscreen_paused || self.session_paused {
            return;
        }
        for fi in &mut self.free_icons {
            if fi.is_recycle_bin() && fi.is_visible() {
                fi.refresh_icon_if_needed(&self.gpu, &mut self.icons);
            }
        }
        if self.boxes_visible {
            for bx in &mut self.boxes {
                if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                    if bcfg
                        .items
                        .iter()
                        .any(|it| is_recycle_bin_target(&it.target))
                    {
                        bx.render(&self.gpu, &mut self.icons, bcfg);
                    }
                }
            }
        }
    }

    pub fn set_recycle_bin_visible(&mut self, visible: bool) {
        self.config.show_recycle_bin = visible;
        if visible {
            self.ensure_recycle_bin_in_config();
        }
        let _ = self.save_config_now();
        self.refresh_all_boxes();
        if visible {
            self.sync_desktop_layer_z_order(true);
        }
    }

    pub fn sync_free_icons(&mut self) {
        let valid_ids: HashSet<&str> = self
            .config
            .free_icons
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        self.free_icons.retain(|w| valid_ids.contains(w.id.as_str()));

        let mut visible_flags = Vec::with_capacity(self.config.free_icons.len());
        for fcfg in &self.config.free_icons {
            visible_flags.push(self.free_icon_should_be_visible(fcfg));
        }

        for (fcfg, should_vis) in self.config.free_icons.iter().zip(visible_flags) {
            if let Some(existing) = self.free_icons.iter_mut().find(|w| w.id == fcfg.id) {
                if !should_vis && existing.is_selected() {
                    existing.set_selected(&self.gpu, false);
                }
                existing.sync_from_config(&self.gpu, fcfg, &mut self.icons, should_vis);
            } else if let Ok(win) = FreeDesktopIconWindow::create(
                &self.gpu,
                fcfg,
                &mut self.icons,
                should_vis,
            ) {
                self.free_icons.push(win);
            }
        }
    }

    pub fn record_known_desktop_path(&mut self, path: &Path) {
        self.known_desktop_paths
            .insert(normalize_path(&path.to_string_lossy()));
    }

    pub fn sync_known_desktop_paths_from(&mut self, current_paths: &[PathBuf]) {
        self.known_desktop_paths = current_paths
            .iter()
            .map(|p| normalize_path(&p.to_string_lossy()))
            .collect();
    }

    /// 局部精准刷新指定 tag 集合对应的格子，避免一个文件夹变动引起全局重载
    pub fn refresh_boxes_for_tags(&mut self, tags: &HashSet<usize>) {
        self.icons.invalidate_path_keys();
        if tags.contains(&DESKTOP_WATCHER_TAG) {
            self.prune_missing_with_grace();
        }
        let defer_render = !self.boxes_visible || self.fullscreen_paused || self.session_paused;
        for bx in &mut self.boxes {
            let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) else {
                continue;
            };
            let affected = match bcfg.mode {
                BoxMode::DesktopGroup | BoxMode::DesktopInbox => tags.contains(&DESKTOP_WATCHER_TAG),
                BoxMode::Folder => bx.watcher_tag().map(|t| tags.contains(&t)).unwrap_or(false),
                BoxMode::Shortcuts => false,
            };
            if !affected {
                continue;
            }
            if defer_render {
                bx.mark_dirty_when_hidden();
                continue;
            }
            bx.reload_entries(bcfg, &self.config);
            bx.render(&self.gpu, &mut self.icons, bcfg);
        }
        if tags.contains(&DESKTOP_WATCHER_TAG) {
            self.sync_free_icons();
            if !defer_render {
                for fi in &mut self.free_icons {
                    fi.refresh_icon_if_needed(&self.gpu, &mut self.icons);
                }
            }
            let cur = scan_desktop_entry_paths();
            self.sync_known_desktop_paths_from(&cur);
        }
        self.sync_selection_watch();
        self.schedule_idle_trim();
    }

    /// 程序内主动删除后的零延迟刷新：立即移除已删除条目并刷新格子、自由图标与回收站状态
    pub fn refresh_all_boxes_after_delete(&mut self) {
        let pruned = prune_missing_desktop_group_items(&mut self.config);
        self.missing_since.clear();
        unsafe {
            let _ = KillTimer(self.coord_hwnd, TIMER_PRUNE_GRACE);
        }
        if pruned {
            self.mark_config_dirty();
        }
        self.refresh_all_boxes();
        self.refresh_recycle_bin_icon();
    }

    pub fn refresh_all_boxes(&mut self) {
        self.icons.invalidate_path_keys();
        self.prune_missing_with_grace();
        let defer_render = !self.boxes_visible || self.fullscreen_paused || self.session_paused;
        for bx in &mut self.boxes {
            if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                if defer_render {
                    bx.mark_dirty_when_hidden();
                    continue;
                }
                bx.reload_entries(bcfg, &self.config);
                bx.render(&self.gpu, &mut self.icons, bcfg);
            }
        }
        self.sync_free_icons();
        if !defer_render {
            self.refresh_recycle_bin_icon();
        }
        if !defer_render {
            for fi in &mut self.free_icons {
                fi.refresh_icon_if_needed(&self.gpu, &mut self.icons);
            }
        }
        let cur = scan_desktop_entry_paths();
        self.sync_known_desktop_paths_from(&cur);
        self.sync_selection_watch();
        self.schedule_idle_trim();
    }

    pub fn rebuild_all_boxes(&mut self) {
        self.selection_watch.disarm();
        self.stop_selection_watch_timer();
        self.clear_header_tooltip();
        self.boxes.clear();
        for bcfg in &self.config.boxes {
            if let Ok(bx) = DesktopBoxWindow::create(
                &self.gpu,
                self.coord_hwnd,
                bcfg,
                &self.config,
                &mut self.icons,
                self.boxes_visible,
            ) {
                self.boxes.push(bx);
            }
        }
        self.sync_free_icons();
        self.sync_desktop_layer_z_order(true);
        self.schedule_zorder_recheck();
        self.schedule_idle_trim();
    }

    pub fn schedule_zorder_recheck(&self) {
        unsafe {
            SetTimer(self.coord_hwnd, TIMER_ZORDER_RECHECK, 180, None);
            SetTimer(self.coord_hwnd, TIMER_ZORDER_RECHECK_LATE, 700, None);
        }
    }

    /// 统一桌面层 Z-Order 自愈：
    /// 使用单次 `EnumWindows` 同时判定覆盖与最底层外部普通应用，并用 `DeferWindowPos` 原子链式放置：
    /// 外部普通应用 > (非置顶 Dock) > 桌面格子 > 自由图标 > 桌面时钟 > 壁纸层。
    pub fn sync_desktop_layer_z_order(&mut self, force: bool) {
        let include_dock = !self.config.dock.always_on_top
            && !self.dock.is_elevated_for_interaction()
            && !self.dock.is_topmost_active()
            && self.dock.is_visible()
            && !self.fullscreen_paused;
        let mut own_hwnds = Vec::with_capacity(self.boxes.len() + self.free_icons.len() + 2);
        if include_dock {
            own_hwnds.push(self.dock.hwnd);
        }
        if self.boxes_visible {
            for bx in &self.boxes {
                if bx.is_visible() {
                    own_hwnds.push(bx.hwnd);
                }
            }
            for fi in &self.free_icons {
                if fi.is_visible() {
                    own_hwnds.push(fi.hwnd);
                }
            }
        }
        if self.clock.is_visible() {
            own_hwnds.push(self.clock.hwnd);
        }
        if own_hwnds.is_empty() {
            return;
        }
        let inspect = inspect_desktop_layer_z_order(std::process::id(), &own_hwnds);
        let need_demote_from_elevated = self.boxes_elevated && inspect.lowest_external_app.is_some();
        if !force
            && !inspect.any_covered_by_desktop
            && !inspect.any_above_external_app
            && !need_demote_from_elevated
        {
            return;
        }
        let insert_after = inspect.lowest_external_app.unwrap_or(HWND_TOP);
        self.boxes_elevated = inspect.lowest_external_app.is_none();

        place_windows_in_z_chain(&own_hwnds, insert_after);
        if inspect.lowest_external_app.is_none() && !include_dock {
            self.dock.ensure_above_desktop_layer();
        }
    }

    pub fn raise_all_boxes(&mut self) {
        self.sync_desktop_layer_z_order(false);
    }

    pub fn toggle_boxes_visible(&mut self) {
        self.boxes_visible = !self.boxes_visible;
        if !self.boxes_visible {
            self.clear_header_tooltip();
            self.clear_all_selections_except(None);
        }
        let mut need_dcomp_commit = false;
        for bx in &mut self.boxes {
            if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                if bx.set_visible_batch(
                    &self.gpu,
                    &mut self.icons,
                    bcfg,
                    &self.config,
                    self.boxes_visible,
                ) {
                    need_dcomp_commit = true;
                }
            }
        }
        for fi in &mut self.free_icons {
            if fi.set_visible_batch(&self.gpu, &mut self.icons, self.boxes_visible) {
                need_dcomp_commit = true;
            }
        }
        if need_dcomp_commit {
            self.gpu.commit_dcomp();
        }
        if self.boxes_visible {
            self.sync_desktop_layer_z_order(true);
        }
        self.schedule_idle_trim();
    }

    pub fn set_all_boxes_collapsed(&mut self, collapsed: bool) {
        let mut any = false;
        for b in &mut self.config.boxes {
            if b.collapsed != collapsed {
                b.collapsed = collapsed;
                any = true;
            }
        }
        if any {
            for bx in &mut self.boxes {
                if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                    bx.apply_geometry_from_config(&self.gpu, bcfg);
                    bx.render(&self.gpu, &mut self.icons, bcfg);
                }
            }
            self.mark_config_dirty();
            self.schedule_idle_trim();
        }
    }

    pub fn on_display_change(&mut self) {
        invalidate_taskbar_auto_hide_cache();
        self.gpu.check_device_health();
        let dpi = get_window_dpi(self.dock.hwnd);
        let _ = self.icons.update_dpi(dpi);
        self.tray.refresh_icon_for_dpi();
        self.dock
            .on_dpi_or_display_change(&self.gpu, &mut self.icons, &self.config);
        self.clock
            .on_dpi_or_display_change(&self.gpu, &self.config.clock);
        for bx in &mut self.boxes {
            if let Some(bcfg) = self.config.boxes.iter().find(|c| c.id == bx.id) {
                bx.on_dpi_change(&self.gpu, &mut self.icons, bcfg);
            }
        }
        for fi in &mut self.free_icons {
            if let Some(fcfg) = self.config.free_icons.iter().find(|c| c.id == fi.id) {
                fi.on_dpi_change(&self.gpu, &mut self.icons, fcfg);
            }
        }
        self.sync_taskbar_poll_timer();
        self.sync_desktop_layer_z_order(true);
        self.schedule_zorder_recheck();
        self.schedule_idle_trim();
    }

    pub fn add_box(&mut self, bcfg: DesktopBoxConfig) {
        let idx = self.config.boxes.len();
        self.config.boxes.push(bcfg);
        let _ = self.save_config_now();
        if let Ok(bx) = DesktopBoxWindow::create(
            &self.gpu,
            self.coord_hwnd,
            &self.config.boxes[idx],
            &self.config,
            &mut self.icons,
            self.boxes_visible,
        ) {
            self.boxes.push(bx);
        }
        self.sync_desktop_layer_z_order(true);
        self.schedule_idle_trim();
    }
}

thread_local! {
    static APP: RefCell<Option<AppRuntime>> = const { RefCell::new(None) };
}

pub fn with_app_mut<R>(f: impl FnOnce(&mut AppRuntime) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut borrow = cell.try_borrow_mut().ok()?;
        let app = borrow.as_mut()?;
        Some(f(app))
    })
}

pub fn mutate_config_and_refresh_dock(f: impl FnOnce(&mut AppConfig)) {
    with_app_mut(|app| {
        f(&mut app.config);
        let _ = app.save_config_now();
        app.refresh_dock_windows();
    });
}

pub fn mutate_box(box_id: &str, f: impl FnOnce(&mut DesktopBoxConfig)) {
    with_app_mut(|app| {
        if let Some(cfg_idx) = app.config.boxes.iter().position(|b| b.id == box_id) {
            f(&mut app.config.boxes[cfg_idx]);
            let _ = app.save_config_now();
            let bcfg = &app.config.boxes[cfg_idx];
            if let Some(bx) = app.boxes.iter_mut().find(|b| b.id == box_id) {
                bx.apply_geometry_from_config(&app.gpu, bcfg);
                if bx.is_visible() {
                    bx.reload_entries(bcfg, &app.config);
                    bx.render(&app.gpu, &mut app.icons, bcfg);
                } else {
                    bx.mark_dirty_when_hidden();
                }
            }
            app.schedule_idle_trim();
        }
    });
}

pub fn mutate_clock(f: impl FnOnce(&mut ClockConfig)) {
    with_app_mut(|app| {
        f(&mut app.config.clock);
        let _ = app.save_config_now();
        app.clock.sync_from_config(&app.gpu, &app.config.clock);
        app.sync_fullscreen_pause();
        app.clock
            .set_paused(&app.gpu, &app.config.clock, app.session_paused || app.fullscreen_paused);
        app.schedule_idle_trim();
    });
}

pub fn remove_box_by_id(box_id: &str) {
    with_app_mut(|app| {
        app.config.boxes.retain(|b| b.id != box_id);
        app.boxes.retain(|b| b.id != box_id);
        let _ = app.save_config_now();
        app.refresh_all_boxes();
    });
}

pub fn place_file_as_free_icon(source_box_id: &str, file_path: &str, drop_screen_pt: POINT) {
    place_files_as_free_icons(
        vec![(Some(source_box_id.to_string()), file_path.to_string())],
        drop_screen_pt,
    );
}

/// 纯几何布局：从落点附近为批量自由图标分配互不重叠的坐标；
/// 贴边时自动向左/向上反向扩展并避开已有图标槽位，杜绝全部 clamp 到同一角落。
#[allow(clippy::too_many_arguments)]
fn compute_batch_free_icon_positions(
    rc_mon: RECT,
    safe_bottom: i32,
    px_w: i32,
    px_h: i32,
    step_x: i32,
    step_y: i32,
    base_x: i32,
    base_y: i32,
    count: usize,
    existing_occupied: &[(i32, i32)],
) -> Vec<(i32, i32)> {
    let max_x = (rc_mon.right - px_w).max(rc_mon.left);
    let max_y = (safe_bottom - px_h).max(rc_mon.top);
    let sx = step_x.max(px_w).max(1);
    let sy = step_y.max(px_h).max(1);
    let start_x = base_x.clamp(rc_mon.left, max_x);
    let start_y = base_y.clamp(rc_mon.top, max_y);

    let collides = |x: i32, y: i32, occ: &[(i32, i32)]| -> bool {
        let tx = (px_w * 3) / 5;
        let ty = (px_h * 3) / 5;
        occ.iter()
            .any(|&(ox, oy)| (x - ox).abs() < tx && (y - oy).abs() < ty)
    };

    let mut occupied: Vec<(i32, i32)> = existing_occupied.to_vec();
    let mut out = Vec::with_capacity(count);
    let max_cols = (((max_x - rc_mon.left) / sx) + 2).max(1);
    let max_rows = (((max_y - rc_mon.top) / sy) + 2).max(1);

    // 生成候选列（优先从落点列向右扩展，再向左回填）与候选行（优先向下，再向上回填）
    let mut xs = Vec::new();
    let mut c = 0i32;
    while c < max_cols {
        let xr = start_x + c * sx;
        if xr <= max_x {
            xs.push(xr);
        }
        if c > 0 {
            let xl = start_x - c * sx;
            if xl >= rc_mon.left {
                xs.push(xl);
            }
        }
        c += 1;
    }
    if xs.is_empty() {
        xs.push(start_x);
    }

    let mut ys = Vec::new();
    let mut r = 0i32;
    while r < max_rows {
        let yd = start_y + r * sy;
        if yd <= max_y {
            ys.push(yd);
        }
        if r > 0 {
            let yu = start_y - r * sy;
            if yu >= rc_mon.top {
                ys.push(yu);
            }
        }
        r += 1;
    }
    if ys.is_empty() {
        ys.push(start_y);
    }

    // 贴边标准网格（当落点偏移导致主网格比屏幕最大容量少整列/整行时作为无重叠补充扫描）
    let mut edge_xs = Vec::new();
    let mut ex = rc_mon.left;
    while ex <= max_x {
        edge_xs.push(ex);
        ex += sx;
    }
    if edge_xs.is_empty() {
        edge_xs.push(rc_mon.left);
    }
    let mut edge_ys = Vec::new();
    let mut ey = rc_mon.top;
    while ey <= max_y {
        edge_ys.push(ey);
        ey += sy;
    }
    if edge_ys.is_empty() {
        edge_ys.push(rc_mon.top);
    }

    for i in 0..count {
        let mut chosen = None;
        'search: for &cx in &xs {
            for &cy in &ys {
                if !collides(cx, cy, &occupied) {
                    chosen = Some((cx, cy));
                    break 'search;
                }
            }
        }
        if chosen.is_none() {
            'edge_search: for &cx in &edge_xs {
                for &cy in &edge_ys {
                    if !collides(cx, cy, &occupied) {
                        chosen = Some((cx, cy));
                        break 'edge_search;
                    }
                }
            }
        }
        let pos = chosen.unwrap_or_else(|| {
            // 仅在屏幕物理上确实无法再放下无碰撞位置时，按二维错位平铺
            let col = (i as i32) % 16;
            let row = ((i as i32) / 16) % 16;
            (
                (start_x - col * 14).clamp(rc_mon.left, max_x),
                (start_y - row * 14).clamp(rc_mon.top, max_y),
            )
        });
        occupied.push(pos);
        out.push(pos);
    }
    out
}

pub(crate) fn check_free_icon_capacity(
    existing: &[FreeIconConfig],
    incoming_norms: &[String],
) -> Result<(), String> {
    let existing_norms: HashSet<String> = existing
        .iter()
        .map(|fi| normalize_path(&fi.target))
        .collect();
    let net_new = incoming_norms
        .iter()
        .filter(|n| !existing_norms.contains(n.as_str()))
        .count();
    let projected = existing.len() + net_new;
    if projected > MAX_FREE_ICONS_COUNT {
        return Err(format!(
            "桌面自由图标总数将达到 {} 个（超过上限 {} 个），已取消本次摆放并保留原分组。",
            projected, MAX_FREE_ICONS_COUNT
        ));
    }
    Ok(())
}

pub fn place_files_as_free_icons(items: Vec<(Option<String>, String)>, drop_screen_pt: POINT) {
    if items.is_empty() {
        return;
    }
    let capacity_err: Option<(HWND, String)> = with_app_mut(|app| {
        let dpi = get_window_dpi(app.dock.hwnd);
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let px_w = scale_i32(FREE_ICON_W_DIP, dpi);
        let px_h = scale_i32(FREE_ICON_H_DIP, dpi);
        let step_y = scale_i32(FREE_ICON_H_DIP + 10, dpi).max(px_h);
        let step_x = scale_i32(FREE_ICON_W_DIP + 12, dpi).max(px_w);
        let base_x = drop_screen_pt.x - px_w / 2;
        let base_y = drop_screen_pt.y - px_h / 2;

        let mut seen = HashSet::new();
        let mut valid_items: Vec<(Option<String>, String, String)> = Vec::new();
        for (source_box_id, file_path) in items {
            let norm = normalize_path(&file_path);
            if seen.insert(norm.clone())
                && (is_recycle_bin_target(&file_path) || Path::new(&file_path).exists())
            {
                valid_items.push((source_box_id, file_path, norm));
            }
        }
        if valid_items.is_empty() {
            return None;
        }
        let incoming_norms: Vec<String> = valid_items.iter().map(|(_, _, n)| n.clone()).collect();
        if let Err(msg) = check_free_icon_capacity(&app.config.free_icons, &incoming_norms) {
            return Some((app.coord_hwnd, msg));
        }
        let moving_norms: HashSet<String> = incoming_norms.into_iter().collect();
        let occupied: Vec<(i32, i32)> = app
            .config
            .free_icons
            .iter()
            .filter(|fi| !moving_norms.contains(&normalize_path(&fi.target)))
            .map(|fi| (scale_i32(fi.x, dpi), scale_i32(fi.y, dpi)))
            .collect();
        let slots = compute_batch_free_icon_positions(
            rc_mon,
            safe_bottom,
            px_w,
            px_h,
            step_x,
            step_y,
            base_x,
            base_y,
            valid_items.len(),
            &occupied,
        );

        for ((source_box_id, file_path, norm), (px_x, px_y)) in valid_items.into_iter().zip(slots) {
            let dip_x = unscale_i32(px_x, dpi);
            let dip_y = unscale_i32(px_y, dpi);

            for b in &mut app.config.boxes {
                if b.mode == BoxMode::DesktopGroup
                    || (source_box_id.as_deref() == Some(b.id.as_str())
                        && b.mode == BoxMode::Shortcuts)
                {
                    b.items.retain(|it| normalize_path(&it.target) != norm);
                }
            }

            if let Some(existing) = app
                .config
                .free_icons
                .iter_mut()
                .find(|f| normalize_path(&f.target) == norm)
            {
                existing.x = dip_x;
                existing.y = dip_y;
                let eid = existing.id.clone();
                if let Some(win) = app.free_icons.iter_mut().find(|w| w.id == eid) {
                    let fcfg = FreeIconConfig {
                        id: eid,
                        target: file_path,
                        x: dip_x,
                        y: dip_y,
                    };
                    win.sync_from_config(&app.gpu, &fcfg, &mut app.icons, app.boxes_visible);
                }
            } else {
                let id = if is_recycle_bin_target(&file_path) {
                    RECYCLE_BIN_ICON_ID.to_string()
                } else {
                    app.config.next_free_icon_id()
                };
                app.config.free_icons.push(FreeIconConfig {
                    id,
                    target: file_path,
                    x: dip_x,
                    y: dip_y,
                });
            }
        }

        let _ = app.save_config_now();
        app.refresh_all_boxes();
        None
    })
    .flatten();
    if let Some((owner, msg)) = capacity_err {
        info_dialog(owner, "已达自由图标数量上限", &msg);
    }
}

/// 跨窗口批量打开（超过 8 项时先确认，防止误触同时拉起数十个进程）
pub fn execute_open_items(owner: HWND, paths: &[String]) {
    let unique = dedup_paths(paths);
    if unique.is_empty() {
        return;
    }
    if unique.len() > 8
        && !confirm_dialog(
            owner,
            "确认批量打开",
            &format!("确定要同时打开选中的 {} 项吗？", unique.len()),
        )
    {
        return;
    }
    for p in unique {
        shell_open(&p, "");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletePlan {
    pub shortcut_removals: Vec<(String, String)>,
    pub disk_targets: Vec<String>,
}

/// 统一生成跨格删除操作清单，供右键菜单文案与实际删除执行共用
pub fn build_delete_plan(
    items: &[(Option<String>, String)],
    shortcut_box_ids: &HashSet<String>,
) -> DeletePlan {
    let mut shortcut_removals = Vec::new();
    let mut disk_targets = Vec::new();
    let mut seen_disk = HashSet::new();
    for (src_id, path) in items {
        if is_recycle_bin_target(path) {
            continue;
        }
        let is_shortcut_src = src_id
            .as_deref()
            .is_some_and(|id| shortcut_box_ids.contains(id));
        if is_shortcut_src {
            if let Some(id) = src_id {
                shortcut_removals.push((id.clone(), normalize_path(path)));
            }
        } else {
            let norm = normalize_path(path);
            if seen_disk.insert(norm) {
                disk_targets.push(path.clone());
            }
        }
    }
    DeletePlan {
        shortcut_removals,
        disk_targets,
    }
}

pub fn format_delete_menu_label(plan: &DeletePlan) -> String {
    let s_cnt = plan.shortcut_removals.len();
    let d_cnt = plan.disk_targets.len();
    match (s_cnt, d_cnt) {
        (0, 0) => "删除所选\tDelete".to_string(),
        (s, 0) => format!("从快捷格子移出（{} 项，不删原文件）\tDelete", s),
        (0, d) => format!("删除（{} 项，移到回收站）\tDelete", d),
        (s, d) => format!("移除 {} 个快捷入口，回收 {} 个原文件…\tDelete", s, d),
    }
}

fn format_mixed_delete_confirm(plan: &DeletePlan) -> String {
    let preview: Vec<&str> = plan
        .disk_targets
        .iter()
        .take(8)
        .map(|s| s.as_str())
        .collect();
    let non_empty_dirs = plan
        .disk_targets
        .iter()
        .filter(|s| {
            let p = Path::new(s.as_str());
            p.is_dir()
                && std::fs::read_dir(p)
                    .map(|mut rd| rd.next().is_some())
                    .unwrap_or(false)
        })
        .count();
    let mut msg = format!(
        "所选项目包含两类操作：\n\n• 从快捷格子移出 {} 个入口（不删原文件）\n• 将以下 {} 个磁盘原文件移到回收站：\n{}",
        plan.shortcut_removals.len(),
        plan.disk_targets.len(),
        preview.join("\n")
    );
    if plan.disk_targets.len() > 8 {
        msg.push_str(&format!("\n…等共 {} 项", plan.disk_targets.len()));
    }
    if non_empty_dirs > 0 {
        msg.push_str(&format!(
            "\n\n注意：其中包含 {} 个非空文件夹及其全部内容。",
            non_empty_dirs
        ));
    }
    msg.push_str("\n\n确认执行以上两类操作吗？（点「取消」后两者均保持原状）");
    msg
}

/// 跨窗口批量删除/移出（混选时统一弹一次明确清单确认，取消则两类都不动）
pub fn execute_delete_selected_items(
    owner: HWND,
    items: Vec<(Option<String>, String)>,
    shortcut_box_ids: &HashSet<String>,
) {
    if items.is_empty() {
        return;
    }
    let plan = build_delete_plan(&items, shortcut_box_ids);

    with_app_mut(|app| app.pause_selection_watch());
    if !plan.shortcut_removals.is_empty() && plan.disk_targets.is_empty() {
        with_app_mut(|app| {
            app.remove_shortcut_items_from_boxes(&plan.shortcut_removals, None);
        });
    } else if !plan.shortcut_removals.is_empty() && !plan.disk_targets.is_empty() {
        let prompt = format_mixed_delete_confirm(&plan);
        if confirm_dialog(owner, "确认混合删除与移出", &prompt)
            && crate::shell_ops::recycle_files_batch_preconfirmed(owner, &plan.disk_targets)
        {
            with_app_mut(|app| {
                app.remove_shortcut_items_from_boxes(&plan.shortcut_removals, None);
                app.refresh_all_boxes_after_delete();
            });
        }
    } else if !plan.disk_targets.is_empty()
        && crate::shell_ops::recycle_files_batch(owner, &plan.disk_targets)
    {
        with_app_mut(|app| {
            app.refresh_all_boxes_after_delete();
        });
    }
    with_app_mut(|app| app.resume_selection_watch(true));
}

fn dedup_paths(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if seen.insert(normalize_path(p)) {
            out.push(p.clone());
        }
    }
    out
}

pub fn shortcut_box_ids_snapshot() -> HashSet<String> {
    with_app_mut(|app| {
        app.config
            .boxes
            .iter()
            .filter(|b| b.mode == BoxMode::Shortcuts)
            .map(|b| b.id.clone())
            .collect()
    })
    .unwrap_or_default()
}

pub fn return_free_icon_to_inbox(icon_id: &str) {
    with_app_mut(|app| {
        app.config.free_icons.retain(|f| f.id != icon_id);
        let _ = app.save_config_now();
        app.refresh_all_boxes();
    });
}

fn has_recycle_bin_anywhere(cfg: &AppConfig) -> bool {
    if cfg
        .free_icons
        .iter()
        .any(|f| is_recycle_bin_target(&f.target))
    {
        return true;
    }
    cfg.boxes.iter().any(|b| {
        matches!(b.mode, BoxMode::DesktopGroup | BoxMode::Shortcuts)
            && b.items.iter().any(|it| is_recycle_bin_target(&it.target))
    })
}

fn free_icon_should_be_visible(
    boxes_visible: bool,
    show_recycle_bin: bool,
    is_recycle_bin: bool,
    target_exists_or_offline: bool,
) -> bool {
    if !boxes_visible {
        return false;
    }
    if is_recycle_bin {
        show_recycle_bin
    } else {
        target_exists_or_offline
    }
}

fn compute_default_recycle_bin_pos_in_bounds(
    screen_w_dip: i32,
    screen_h_dip: i32,
    occupied: &[(i32, i32, i32, i32)],
) -> (i32, i32) {
    let margin_x = 16;
    let margin_y = 20;
    let icon_w = FREE_ICON_W_DIP;
    let icon_h = FREE_ICON_H_DIP;
    let safe_bottom = (screen_h_dip - 88).max(icon_h + margin_y);
    let max_x = (screen_w_dip - icon_w - margin_x).max(margin_x);
    let step_x = icon_w + 14;
    let step_y = icon_h + 14;

    let overlaps = |x: i32, y: i32| {
        occupied.iter().any(|&(ox, oy, ow, oh)| {
            x < ox + ow && x + icon_w > ox && y < oy + oh && y + icon_h > oy
        })
    };

    // 优先尝试底部左右角与右侧空白列，避免覆盖已整理格子与 Dock
    let preferred_x = [margin_x, max_x];
    let mut y = safe_bottom - icon_h;
    while y >= margin_y {
        for &x in &preferred_x {
            if !overlaps(x, y) {
                return (x, y);
            }
        }
        y -= step_y;
    }

    let mut x = max_x;
    while x >= margin_x {
        let mut cy = safe_bottom - icon_h;
        while cy >= margin_y {
            if !overlaps(x, cy) {
                return (x, cy);
            }
            cy -= step_y;
        }
        x -= step_x;
    }
    (margin_x, (safe_bottom - icon_h).max(margin_y))
}

fn compute_default_recycle_bin_pos(cfg: &AppConfig) -> (i32, i32) {
    let dpi = 96.0f32;
    let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
    let sw = unscale_i32(rc_mon.right - rc_mon.left, dpi).max(800);
    let sh = unscale_i32(safe_bottom - rc_mon.top + 88, dpi).max(600);
    let mut occupied: Vec<(i32, i32, i32, i32)> = cfg
        .boxes
        .iter()
        .map(|b| (b.x, b.y, b.width, if b.collapsed { 38 } else { b.height }))
        .collect();
    for fi in &cfg.free_icons {
        occupied.push((fi.x, fi.y, FREE_ICON_W_DIP, FREE_ICON_H_DIP));
    }
    if cfg.clock.enabled {
        let cx = cfg.clock.x.unwrap_or_else(|| (sw - cfg.clock.width) / 2);
        occupied.push((cx, cfg.clock.y, cfg.clock.width, cfg.clock.height));
    }
    compute_default_recycle_bin_pos_in_bounds(sw, sh, &occupied)
}

fn restore_native_desktop_icons_on_exit(owner: HWND) {
    if !HID_NATIVE_ICONS.load(Ordering::Acquire) {
        return;
    }
    if restore_desktop_icons_with_retry(3) {
        HID_NATIVE_ICONS.store(false, Ordering::Release);
        with_app_mut(|app| {
            if app.config.hid_native_desktop_icons {
                app.config.hid_native_desktop_icons = false;
                let _ = app.save_config_now();
            }
        });
    } else {
        info_dialog(
            owner,
            "未能自动恢复桌面图标",
            "退出时未能自动恢复 Windows 原生桌面图标（Explorer 可能暂时无响应）。\n\n请在桌面空白处右键「查看 → 显示桌面图标」手动恢复，或运行 ClearDesk.exe --restore-desktop-icons。",
        );
    }
}

fn should_auto_hide_native_icons_on_startup(has_organized: bool, created_box_count: usize) -> bool {
    has_organized && created_box_count > 0
}

fn apply_native_desktop_icons_visible(visible: bool) -> bool {
    let ok = set_desktop_icons_visible(visible);
    if ok {
        HID_NATIVE_ICONS.store(!visible, Ordering::Release);
        with_app_mut(|app| {
            if app.config.hid_native_desktop_icons != !visible {
                app.config.hid_native_desktop_icons = !visible;
                let _ = app.save_config_now();
            }
            // 向 SHELLDLL_DefView 发送 0x7402 后 Explorer 可能重排 Progman/WorkerW，立即且延迟一次自愈层级
            app.sync_desktop_layer_z_order(true);
            app.schedule_zorder_recheck();
        });
    }
    ok
}

fn apply_native_desktop_icons_visible_with_notice(owner: HWND, visible: bool) {
    if !apply_native_desktop_icons_visible(visible) {
        let action = if visible { "恢复显示" } else { "隐藏" };
        info_dialog(
            owner,
            "系统桌面图标切换失败",
            &format!(
                "未能{} Windows 原生桌面图标（可能原因：Explorer 暂时无响应、运行权限不一致或第三方桌面壁纸接管了桌面层）。\n\n可在桌面空白处右键「查看 → 显示桌面图标」手动切换。",
                action
            ),
        );
    }
}

fn run_organize_desktop_interactive(owner: HWND) {
    let dpi = with_app_mut(|app| get_window_dpi(app.dock.hwnd)).unwrap_or(96.0);
    let res = with_app_mut(|app| {
        let report = organize_desktop_virtual(&mut app.config, dpi);
        if report.is_ok() {
            app.boxes_visible = true;
            app.rebuild_all_boxes();
        }
        report
    });

    match res {
        Some(Ok(r)) => {
            if r.incremental {
                let total_added = r.apps + r.dirs + r.files;
                let summary = if total_added == 0 {
                    "当前桌面所有文件均已归类，原有的自定义分组、桌面自由图标与手动顺序已完整保留。".to_string()
                } else {
                    format!(
                        "已增量归类新增的桌面项目（原有自定义分组、自由图标与手动排序均完整保留）：\n\n• 新增应用程序：{} 项\n• 新增文件夹：{} 项\n• 新增文档与文件：{} 项",
                        r.apps, r.dirs, r.files
                    )
                };
                if is_desktop_icons_visible() {
                    let hide = confirm_dialog(
                        owner,
                        "增量整理完成",
                        &format!(
                            "{}\n\n检测到 Windows 原生桌面图标当前仍处于显示状态，是否顺便隐藏以免与格子重复显示？",
                            summary
                        ),
                    );
                    if hide {
                        apply_native_desktop_icons_visible_with_notice(owner, false);
                    }
                } else {
                    info_dialog(owner, "增量整理完成", &summary);
                }
            } else if is_desktop_icons_visible() {
                let hide = confirm_dialog(
                    owner,
                    "一键整理完成（原路径 100% 未改动）",
                    &format!(
                        "已按类别建立 4 个桌面格子（已自动避让顶部时钟，所有文件仍保留在原 Desktop 路径）：\n\n• 应用程序：{} 项\n• 文件夹：{} 项\n• 文档与文件：{} 项\n• 桌面未分类：以后你在桌面新建的文件都会实时出现在这里\n\n是否顺便隐藏 Windows 原生桌面图标，避免与格子重复显示？",
                        r.apps, r.dirs, r.files
                    ),
                );
                if hide {
                    apply_native_desktop_icons_visible_with_notice(owner, false);
                }
            } else {
                info_dialog(
                    owner,
                    "一键整理完成",
                    &format!(
                        "已建立桌面虚拟分组（所有文件路径 100% 不变）：\n\n• 应用程序：{} 项\n• 文件夹：{} 项\n• 文档与文件：{} 项",
                        r.apps, r.dirs, r.files
                    ),
                );
            }
        }
        Some(Err(e)) => {
            info_dialog(owner, "整理失败", &format!("发生错误（已回退原布局）：{}", e));
        }
        None => {}
    }
}

fn run_clear_organized_interactive(owner: HWND) {
    let ok = confirm_dialog(
        owner,
        "清除桌面整理分组",
        "将移除一键整理生成的 4 个分类格子面板，并恢复显示 Windows 原生桌面图标。\n（你在桌面空白处摆放的自由图标与自定义格子会完整保留，绝不删除任何磁盘文件）\n\n是否继续？",
    );
    if !ok {
        return;
    }

    let save_err = with_app_mut(|app| {
        clear_organized_boxes(&mut app.config);
        let res = app.save_config_now();
        app.rebuild_all_boxes();
        res.err()
    })
    .flatten();
    apply_native_desktop_icons_visible(true);
    if let Some(err) = save_err {
        info_dialog(
            owner,
            "配置暂未写入磁盘",
            &format!(
                "整理分组已清除，但配置文件暂时无法保存：\n{}\n\n程序将自动重试写入，退出前若仍未保存也会再次提醒。",
                err
            ),
        );
    }
}

fn run_save_layout_interactive(owner: HWND) {
    let existing_ts = with_app_mut(|app| app.saved_layout_at.clone()).flatten();
    if let Some(ts) = existing_ts {
        let ok = confirm_dialog(
            owner,
            "覆盖更新记忆布局",
            &format!(
                "当前已有一份记忆布局（保存于 {}）。\n\n要用现在的桌面布局（所有格子位置/大小/外观/分组顺序、自由图标与时钟位置；不含 Dock）覆盖更新吗？",
                ts
            ),
        );
        if !ok {
            return;
        }
    }

    let ts = format_current_local_timestamp();
    let res = with_app_mut(|app| {
        let _ = app.flush_config_if_dirty();
        // 仅在副本上清理缺失入口，绝不修改当前运行配置（避免写入失败或暂时离线导致丢失入口）
        let mut snap_cfg = app.config.clone();
        prune_missing_desktop_group_items(&mut snap_cfg);
        let snap = LayoutSnapshot::capture_from(&snap_cfg, ts.clone());
        match snap.save_default() {
            Ok(()) => {
                app.saved_layout_at = Some(ts.clone());
                Ok((snap.boxes.len(), snap.free_icons.len()))
            }
            Err(e) => Err(e),
        }
    });

    match res {
        Some(Ok((box_count, free_count))) => {
            info_dialog(
                owner,
                "已记忆当前桌面布局",
                &format!(
                    "已保存布局快照（{}）：\n\n• 桌面格子：{} 个（含位置、大小、外观、分组归属与手动顺序）\n• 桌面自由图标：{} 个\n• 桌面时钟布局：已记忆\n• 底部 Dock 固定项：保持独立，不受恢复影响\n\n以后如果桌面布局变乱，随时点击「布局记忆 → 恢复记忆布局」即可一键复原。",
                    ts, box_count, free_count
                ),
            );
        }
        Some(Err(e)) => {
            info_dialog(owner, "记忆布局失败", &format!("无法写入快照文件：{}", e));
        }
        None => {}
    }
}

fn run_restore_layout_interactive(owner: HWND) {
    let snap = match LayoutSnapshot::load_default() {
        Ok(Some(s)) => s,
        Ok(None) => {
            info_dialog(
                owner,
                "尚未记忆布局",
                "请先将桌面格子、自由图标与时钟调整到满意状态，再点击「布局记忆 → 记忆当前桌面布局」。",
            );
            return;
        }
        Err(e) => {
            info_dialog(owner, "读取记忆布局失败", &e);
            return;
        }
    };

    let ok = confirm_dialog(
        owner,
        "恢复记忆布局",
        &format!(
            "确定要恢复到 {} 记忆的桌面布局吗？（{} 个格子、{} 个自由图标与时钟布局）\n\n• 不会删除或移动任何磁盘文件\n• 底部 Dock 固定应用与设置保持不变\n• 记忆之后桌面新增的文件会自动出现在「桌面未分类」格子中",
            snap.saved_at,
            snap.boxes.len(),
            snap.free_icons.len()
        ),
    );
    if !ok {
        return;
    }

    let res = with_app_mut(|app| {
        app.flush_config_if_dirty();
        let backup = app.config.clone();
        snap.apply_to(&mut app.config);
        prune_missing_desktop_group_items(&mut app.config);
        if let Err(e) = app.config.save() {
            app.config = backup;
            return Err(e);
        }
        app.saved_layout_at = Some(snap.saved_at.clone());
        app.boxes_visible = true;
        app.clock.sync_from_config(&app.gpu, &app.config.clock);
        app.rebuild_all_boxes();
        Ok(())
    });

    if let Some(Err(e)) = res {
        info_dialog(
            owner,
            "恢复布局失败",
            &format!("保存恢复后的配置失败（已回退原状态）：{}", e),
        );
    }
}

fn create_new_desktop_group_interactive(owner: HWND) {
    let count = with_app_mut(|app| app.config.boxes.len()).unwrap_or(0);
    if count >= MAX_BOXES_COUNT {
        info_dialog(
            owner,
            "已达格子数量上限",
            &format!("桌面格子数量已达上限（{} 个），请先移除不需要的格子。", MAX_BOXES_COUNT),
        );
        return;
    }
    let default_name = format!("自定义分组 {}", count + 1);
    let Some(title) = prompt_text_dialog(
        owner,
        "新建桌面分组格子",
        "请输入新分组名称（可将其他格子里的程序/文档自由拖进来）：",
        &default_name,
    ) else {
        return;
    };

    with_app_mut(|app| {
        let accents = [
            BoxAccent::Blue,
            BoxAccent::Amber,
            BoxAccent::Emerald,
            BoxAccent::Violet,
        ];
        let accent = accents[app.config.boxes.len() % accents.len()];
        let offset = ((app.config.boxes.len() % 8) as i32) * 32;
        let inherit_opacity = app.config.boxes.first().map(|b| b.opacity).unwrap_or(55);
        let bcfg = DesktopBoxConfig {
            id: app.config.next_box_id(),
            title,
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
            x: 120 + offset,
            y: 120 + offset,
            width: 310,
            height: 260,
            collapsed: false,
            icon_size: 36.0,
            opacity: inherit_opacity,
            sort_by: SortBy::Name,
            sort_ascending: true,
            folders_first: true,
            manual_order: Vec::new(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        };
        app.add_box(bcfg);
    });
}

fn create_new_folder_box_interactive(owner: HWND) {
    let count = with_app_mut(|app| app.config.boxes.len()).unwrap_or(0);
    if count >= MAX_BOXES_COUNT {
        info_dialog(
            owner,
            "已达格子数量上限",
            &format!("桌面格子数量已达上限（{} 个），请先移除不需要的格子。", MAX_BOXES_COUNT),
        );
        return;
    }
    if let Some(folder) = pick_folder_dialog(owner, "选择要作为桌面分组格子映射的文件夹") {
        let title = display_name_from_path(&folder);
        with_app_mut(|app| {
            let offset = ((app.config.boxes.len() % 8) as i32) * 28;
            let inherit_opacity = app.config.boxes.first().map(|b| b.opacity).unwrap_or(55);
            let bcfg = DesktopBoxConfig {
                id: app.config.next_box_id(),
                title,
                mode: BoxMode::Folder,
                view_mode: ViewMode::Grid,
                accent: BoxAccent::Amber,
                folder_path: Some(folder),
                extra_items: Vec::new(),
                items: Vec::new(),
                x: 80 + offset,
                y: 80 + offset,
                width: 320,
                height: 260,
                collapsed: false,
                icon_size: 36.0,
                opacity: inherit_opacity,
                sort_by: SortBy::Name,
                sort_ascending: true,
                folders_first: true,
                manual_order: Vec::new(),
                show_type_badge: false,
                show_item_count: false,
                show_extensions: false,
                show_dot_files: false,
            };
            app.add_box(bcfg);
        });
    }
}

fn create_new_shortcut_box() {
    let hit_limit = with_app_mut(|app| {
        if app.config.boxes.len() >= MAX_BOXES_COUNT {
            return Some(app.coord_hwnd);
        }
        let n = app.config.boxes.len() + 1;
        let offset = ((app.config.boxes.len() % 8) as i32) * 28;
        let inherit_opacity = app.config.boxes.first().map(|b| b.opacity).unwrap_or(55);
        let bcfg = DesktopBoxConfig {
            id: app.config.next_box_id(),
            title: format!("快捷格子 {}", n),
            mode: BoxMode::Shortcuts,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Violet,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
            x: 120 + offset,
            y: 80 + offset,
            width: 300,
            height: 230,
            collapsed: false,
            icon_size: 36.0,
            opacity: inherit_opacity,
            sort_by: SortBy::Manual,
            sort_ascending: true,
            folders_first: true,
            manual_order: Vec::new(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        };
        app.add_box(bcfg);
        None
    })
    .flatten();
    if let Some(owner) = hit_limit {
        info_dialog(
            owner,
            "已达格子数量上限",
            &format!("桌面格子数量已达上限（{} 个），请先移除不需要的格子。", MAX_BOXES_COUNT),
        );
    }
}

fn create_coordinator_window() -> Result<HWND, String> {
    register_window_class(
        COORD_CLASS_NAME,
        Some(coord_wnd_proc),
        Default::default(),
        false,
    );
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(COORD_CLASS_NAME);
        let title = to_wide("RustDeskCoordinator");
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
        .map_err(|e| format!("创建协调窗口失败: {:?}", e))
    }
}

unsafe extern "system" fn coord_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || {
        let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
        if taskbar_created != 0 && msg == taskbar_created {
            invalidate_taskbar_auto_hide_cache();
            let re_added = with_app_mut(|app| {
                let ok = app.tray.re_add();
                app.tracker.rebind_taskbar_hook();
                app.tracker.ensure_taskbar_hook_alive();
                app.sync_taskbar_poll_timer();
                app.dock.on_taskbar_event(&app.config);
                // Explorer 重启后若配置保持隐藏系统原生桌面图标，重新同步隐藏状态
                if HID_NATIVE_ICONS.load(Ordering::Acquire) && is_desktop_icons_visible() {
                    let _ = set_desktop_icons_visible(false);
                }
                // Explorer 重启后会重建 Progman/WorkerW，触发双阶段桌面层 Z-Order 自愈
                app.sync_desktop_layer_z_order(true);
                app.schedule_zorder_recheck();
                SetTimer(hwnd, TIMER_ZORDER_RECHECK_LATE, 900, None);
                ok
            })
            .unwrap_or(true);
            if !re_added {
                TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
                SetTimer(hwnd, TIMER_TRAY_RETRY, 1500, None);
            }
            return LRESULT(0);
        }

        match msg {
            WM_APP_WAKE_INSTANCE => {
                with_app_mut(|app| {
                    if !app.boxes_visible {
                        app.toggle_boxes_visible();
                    }
                    app.raise_all_boxes();
                });
                LRESULT(0)
            }
            WM_APP_WINDOWS_CHANGED => {
                let name_only = wparam.0 != 0;
                if !name_only {
                    with_app_mut(|app| app.pending_windows_full = true);
                }
                SetTimer(hwnd, TIMER_DEBOUNCE_WINDOWS, 65, None);
                LRESULT(0)
            }
            WM_APP_GPU_RECOVER => {
                with_app_mut(|app| app.recover_gpu_device());
                LRESULT(0)
            }
            WM_APP_CONFIG_SAVE_RESULT => {
                if wparam.0 != 0 {
                    let report = Box::from_raw(wparam.0 as *mut AsyncConfigSaveReport);
                    with_app_mut(|app| app.on_async_config_save_report(*report));
                }
                LRESULT(0)
            }
            WM_APP_ASYNC_PASTE_DONE => {
                if wparam.0 != 0 {
                    let res = Box::from_raw(wparam.0 as *mut AsyncPasteResult);
                    let failed_count = res.failed_count;
                    let any_landed = !res.created.is_empty() || !res.virtual_moved.is_empty();
                    let is_cut = res.is_cut;
                    let clip_hwnd = HWND(res.clear_clipboard_hwnd_raw as *mut std::ffi::c_void);
                    with_app_mut(|app| {
                        let mut all_paths = res.virtual_moved;
                        all_paths.extend(res.created);
                        if !all_paths.is_empty() {
                            if let Some(cfg_idx) =
                                app.config.boxes.iter().position(|b| b.id == res.box_id)
                            {
                                let is_virtual_move = is_cut
                                    && matches!(
                                        res.box_mode,
                                        BoxMode::DesktopGroup | BoxMode::DesktopInbox
                                    );
                                let mut cfg_changed = false;
                                for p_str in &all_paths {
                                    let norm = normalize_path(p_str);
                                    if is_virtual_move {
                                        let before_fi = app.config.free_icons.len();
                                        app.config
                                            .free_icons
                                            .retain(|fi| normalize_path(&fi.target) != norm);
                                        if app.config.free_icons.len() != before_fi {
                                            cfg_changed = true;
                                        }
                                        for (bi, b) in app.config.boxes.iter_mut().enumerate() {
                                            if bi != cfg_idx && b.mode == BoxMode::DesktopGroup {
                                                let before = b.items.len();
                                                b.items
                                                    .retain(|it| normalize_path(&it.target) != norm);
                                                if b.items.len() != before {
                                                    cfg_changed = true;
                                                }
                                            }
                                        }
                                    }
                                    if app.config.boxes[cfg_idx].mode == BoxMode::DesktopGroup {
                                        let target_box = &mut app.config.boxes[cfg_idx];
                                        if !target_box
                                            .items
                                            .iter()
                                            .any(|it| normalize_path(&it.target) == norm)
                                        {
                                            let p = Path::new(p_str);
                                            let name = display_name_for_entry(p, p.is_dir(), p_str);
                                            target_box.items.push(ShortcutEntry {
                                                name,
                                                target: p_str.clone(),
                                            });
                                            cfg_changed = true;
                                        }
                                    }
                                }
                                if cfg_changed {
                                    app.mark_config_dirty();
                                }
                            }
                            app.refresh_all_boxes();
                        }
                    });
                    if is_cut && any_landed {
                        clear_clipboard(if clip_hwnd.0.is_null() {
                            hwnd
                        } else {
                            clip_hwnd
                        });
                    }
                    if failed_count > 0 {
                        info_dialog(
                            hwnd,
                            "粘贴结果提醒",
                            &format!(
                                "有 {} 项未能完成粘贴（可能文件不存在、被占用或目标磁盘权限不足）。",
                                failed_count
                            ),
                        );
                    }
                }
                LRESULT(0)
            }
            WM_APP_TASKBAR_MOVED => {
                with_app_mut(|app| {
                    // 浏览器 F11 / 视频全屏不会触发 EVENT_SYSTEM_FOREGROUND，
                    // 在任务栏位移瞬间先核验全屏状态：若主屏正处于全屏，立即隐藏 Dock 且不再跟随任务栏浮现
                    app.sync_fullscreen_pause();
                    if !app.fullscreen_paused && !app.session_paused {
                        app.dock.on_taskbar_event(&app.config);
                    }
                });
                LRESULT(0)
            }
            WM_APP_FOLDER_CHANGED => {
                with_app_mut(|app| {
                    app.pending_folder_tags.insert(wparam.0);
                });
                SetTimer(hwnd, TIMER_DEBOUNCE_FOLDERS, 180, None);
                LRESULT(0)
            }
            WM_APP_ASYNC_DROP_DONE => {
                if wparam.0 != 0 {
                    let result = Box::from_raw(wparam.0 as *mut AsyncDropResult);
                    let fallback_copied_count = result.fallback_copied_count;
                    let failed_count = result.failed_count;
                    with_app_mut(|app| {
                        let removed_free = if result.moved_src_norms.is_empty() {
                            false
                        } else {
                            let before = app.config.free_icons.len();
                            app.config
                                .free_icons
                                .retain(|fi| !result.moved_src_norms.contains(&normalize_path(&fi.target)));
                            app.config.free_icons.len() != before
                        };
                        let mut removed_shortcut = false;
                        for (sid, norm) in &result.shortcut_removals {
                            if let Some(bcfg) = app.config.boxes.iter_mut().find(|b| b.id == *sid) {
                                if bcfg.mode == BoxMode::Shortcuts {
                                    let before = bcfg.items.len();
                                    bcfg.items.retain(|it| normalize_path(&it.target) != *norm);
                                    if bcfg.items.len() != before {
                                        removed_shortcut = true;
                                    }
                                }
                            }
                        }
                        let mut cfg_dirty = removed_free || removed_shortcut;
                        if let Some(ins_idx) = result.precise_insert_idx {
                            if !result.landed_norms.is_empty() {
                                if let Some(cfg_idx) =
                                    app.config.boxes.iter().position(|b| b.id == result.box_id)
                                {
                                    if let Some(bx) =
                                        app.boxes.iter().find(|b| b.id == result.box_id)
                                    {
                                        bx.freeze_current_order_as_manual(
                                            &mut app.config.boxes[cfg_idx],
                                        );
                                    }
                                    insert_manual_order_at(
                                        &mut app.config.boxes[cfg_idx].manual_order,
                                        result.landed_norms,
                                        ins_idx,
                                    );
                                    cfg_dirty = true;
                                }
                            }
                        }
                        if cfg_dirty {
                            app.mark_config_dirty();
                        }
                        app.refresh_all_boxes();
                    });
                    if fallback_copied_count > 0 || failed_count > 0 {
                        let mut parts = Vec::new();
                        if fallback_copied_count > 0 {
                            parts.push(format!(
                                "• {} 项无法移动（如只读/被占用），已保留原文件与源入口并改为复制",
                                fallback_copied_count
                            ));
                        }
                        if failed_count > 0 {
                            parts.push(format!(
                                "• {} 项操作失败，已保留原文件与源入口",
                                failed_count
                            ));
                        }
                        info_dialog(hwnd, "拖放结果提醒", &parts.join("\n"));
                    }
                }
                LRESULT(0)
            }
            WM_APP_RAISE_BOXES => {
                with_app_mut(|app| {
                    app.sync_fullscreen_pause();
                    app.raise_all_boxes();
                    app.schedule_zorder_recheck();
                    app.dock.update_z_order(&app.config);
                    app.on_selection_watch_tick();
                });
                LRESULT(0)
            }
            WM_APP_SINK_BOXES => {
                with_app_mut(|app| {
                    app.sync_fullscreen_pause();
                    app.dock.update_z_order(&app.config);
                    app.sync_desktop_layer_z_order(false);
                    app.on_selection_watch_tick();
                });
                LRESULT(0)
            }
            WM_APP_ORGANIZE_DESKTOP => {
                run_organize_desktop_interactive(hwnd);
                LRESULT(0)
            }
            WM_APP_NEW_DESKTOP_GROUP => {
                create_new_desktop_group_interactive(hwnd);
                LRESULT(0)
            }
            WM_APP_NEW_FOLDER_BOX => {
                create_new_folder_box_interactive(hwnd);
                LRESULT(0)
            }
            WM_APP_NEW_SHORTCUT_BOX => {
                create_new_shortcut_box();
                LRESULT(0)
            }
            WM_APP_TOGGLE_CLOCK => {
                mutate_clock(|c| c.enabled = !c.enabled);
                LRESULT(0)
            }
            WM_APP_SAVE_LAYOUT => {
                run_save_layout_interactive(hwnd);
                LRESULT(0)
            }
            WM_APP_RESTORE_LAYOUT => {
                run_restore_layout_interactive(hwnd);
                LRESULT(0)
            }
            WM_WTSSESSION_CHANGE => {
                let code = wparam.0 as u32;
                if code == WTS_SESSION_LOCK {
                    with_app_mut(|app| app.set_session_paused(true));
                } else if code == WTS_SESSION_UNLOCK {
                    with_app_mut(|app| app.set_session_paused(false));
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                let code = wparam.0 as u32;
                if code == PBT_APMSUSPEND {
                    with_app_mut(|app| {
                        app.flush_config_if_dirty();
                        app.set_session_paused(true);
                    });
                } else if code == PBT_APMRESUMEAUTOMATIC || code == PBT_APMRESUMESUSPEND {
                    with_app_mut(|app| app.set_session_paused(false));
                } else if code == PBT_POWERSETTINGCHANGE && lparam.0 != 0 {
                    // Modern Standby (S0ix) 息屏/亮屏通知：兼容不发 PBT_APMSUSPEND 的现代笔记本
                    let ps = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                    if ps.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && ps.DataLength >= 4 {
                        let state = std::ptr::read_unaligned(ps.Data.as_ptr() as *const u32);
                        with_app_mut(|app| app.set_session_paused(state == 0));
                    }
                }
                LRESULT(1)
            }
            WM_TIMECHANGE => {
                with_app_mut(|app| app.clock.force_refresh(&app.gpu, &app.config.clock));
                LRESULT(0)
            }
            WM_TIMER => {
                match wparam.0 {
                    TIMER_DEBOUNCE_WINDOWS => {
                        let _ = KillTimer(hwnd, TIMER_DEBOUNCE_WINDOWS);
                        with_app_mut(|app| {
                            let full = std::mem::take(&mut app.pending_windows_full);
                            app.refresh_dock_windows_mode(full);
                        });
                    }
                    TIMER_DEBOUNCE_FOLDERS => {
                        let _ = KillTimer(hwnd, TIMER_DEBOUNCE_FOLDERS);
                        let tags = with_app_mut(|app| std::mem::take(&mut app.pending_folder_tags))
                            .unwrap_or_default();
                        if tags.is_empty() {
                            return LRESULT(0);
                        }
                        if tags.contains(&DESKTOP_WATCHER_TAG) {
                            let desktop_fg = is_desktop_foreground();
                            let cur_desktop = scan_desktop_entry_paths();
                            let pending_inline: Option<(HWND, String)> = with_app_mut(|app| {
                                let new_item = detect_desktop_new_item_for_inline_rename(
                                    &app.known_desktop_paths,
                                    &cur_desktop,
                                    desktop_fg,
                                );
                                app.sync_known_desktop_paths_from(&cur_desktop);
                                app.refresh_boxes_for_tags(&tags);
                                if !app.boxes_visible {
                                    return None;
                                }
                                let new_path = new_item?;
                                let new_str = new_path.to_string_lossy().to_string();
                                let inbox_hwnd = app
                                    .config
                                    .boxes
                                    .iter()
                                    .find(|b| b.mode == BoxMode::DesktopInbox)
                                    .and_then(|bcfg| app.boxes.iter().find(|bx| bx.id == bcfg.id))
                                    .map(|bx| bx.hwnd)?;
                                Some((inbox_hwnd, new_str))
                            })
                            .flatten();

                            if let Some((box_hwnd, new_path_str)) = pending_inline {
                                start_inline_rename_in_box(box_hwnd, &new_path_str);
                            }
                        } else {
                            with_app_mut(|app| app.refresh_boxes_for_tags(&tags));
                        }
                    }
                    TIMER_DEBOUNCE_CONFIG_SAVE => {
                        with_app_mut(|app| app.enqueue_async_config_save());
                    }
                    TIMER_ZORDER_RECHECK => {
                        let _ = KillTimer(hwnd, TIMER_ZORDER_RECHECK);
                        with_app_mut(|app| app.sync_desktop_layer_z_order(false));
                    }
                    TIMER_ZORDER_RECHECK_LATE => {
                        let _ = KillTimer(hwnd, TIMER_ZORDER_RECHECK_LATE);
                        with_app_mut(|app| app.sync_desktop_layer_z_order(false));
                    }
                    TIMER_PRUNE_GRACE => {
                        let _ = KillTimer(hwnd, TIMER_PRUNE_GRACE);
                        with_app_mut(|app| {
                            app.prune_missing_with_grace();
                            app.refresh_all_boxes();
                        });
                    }
                    TIMER_FULLSCREEN_WATCH => {
                        with_app_mut(|app| app.sync_fullscreen_pause());
                    }
                    TIMER_TASKBAR_POLL => {
                        with_app_mut(|app| {
                            app.sync_fullscreen_pause();
                            if !app.fullscreen_paused && !app.session_paused {
                                app.dock.on_taskbar_event(&app.config);
                            }
                        });
                    }
                    TIMER_IDLE_TRIM => {
                        let _ = KillTimer(hwnd, TIMER_IDLE_TRIM);
                        with_app_mut(|app| {
                            let mut need_commit = false;
                            if app.guides.release_surface_if_hidden() {
                                need_commit = true;
                            }
                            if app.drag_ghost.release_surface_if_hidden() {
                                need_commit = true;
                            }
                            if app.header_tip.release_surface_if_hidden() {
                                need_commit = true;
                            }
                            if app.dock.trim_hidden_overlays() {
                                need_commit = true;
                            }
                            if need_commit {
                                app.gpu.commit_dcomp();
                            }
                            app.gpu.trim();
                        });
                    }
                    TIMER_TRAY_RETRY => {
                        let done = with_app_mut(|app| {
                            app.tracker.ensure_taskbar_hook_alive();
                            app.tray.is_registered() || app.tray.re_add()
                        })
                        .unwrap_or(true);
                        let tries = TRAY_RETRY_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                        if done || tries >= 12 {
                            let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
                        }
                    }
                    TIMER_SELECTION_WATCH => {
                        with_app_mut(|app| app.on_selection_watch_tick());
                    }
                    TIMER_HEADER_TIP_DELAY => {
                        let _ = KillTimer(hwnd, TIMER_HEADER_TIP_DELAY);
                        with_app_mut(|app| {
                            let fs = app.fullscreen_paused;
                            app.header_tip.show_pending(&app.gpu, fs);
                        });
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                with_app_mut(|app| app.on_display_change());
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                if is_relevant_setting_change(wparam, lparam) {
                    with_app_mut(|app| app.on_display_change());
                }
                LRESULT(0)
            }
            WM_QUERYENDSESSION => {
                with_app_mut(|app| app.flush_config_if_dirty());
                LRESULT(1)
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    with_app_mut(|app| app.flush_config_if_dirty());
                    // 关机/注销时立即快速恢复系统原生桌面图标（不改写已整理配置：
                    // 下次若 ClearDesk 开机自启会自动重新隐藏；若未自启或已删除则原桌面图标完好可见）
                    if HID_NATIVE_ICONS.load(Ordering::Acquire) {
                        set_desktop_icons_visible_fast(true);
                        HID_NATIVE_ICONS.store(false, Ordering::Release);
                    }
                }
                LRESULT(0)
            }
            WM_APP_TRAY => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                if ev == WM_RBUTTONUP {
                    let state = with_app_mut(|app| {
                        (
                            app.boxes_visible,
                            app.dock.is_visible(),
                            app.config.dock.always_on_top,
                            app.config.dock.position_locked,
                            app.clock.is_visible(),
                            app.config.show_recycle_bin,
                            has_organized_boxes(&app.config),
                            app.saved_layout_at.clone(),
                        )
                    });
                    if let Some((
                        boxes_vis,
                        dock_vis,
                        dock_topmost,
                        dock_locked,
                        clock_vis,
                        recycle_vis,
                        has_org,
                        saved_at,
                    )) = state
                    {
                        match show_tray_menu(
                            hwnd,
                            boxes_vis,
                            dock_vis,
                            dock_topmost,
                            dock_locked,
                            clock_vis,
                            recycle_vis,
                            has_org,
                            saved_at.as_deref(),
                        ) {
                            TrayAction::OrganizeDesktop => run_organize_desktop_interactive(hwnd),
                            TrayAction::ClearOrganized => run_clear_organized_interactive(hwnd),
                            TrayAction::SaveLayout => run_save_layout_interactive(hwnd),
                            TrayAction::RestoreLayout => run_restore_layout_interactive(hwnd),
                            TrayAction::ToggleNativeDesktopIcons => {
                                let cur = is_desktop_icons_visible();
                                apply_native_desktop_icons_visible_with_notice(hwnd, !cur);
                            }
                            TrayAction::NewDesktopGroupBox => {
                                create_new_desktop_group_interactive(hwnd)
                            }
                            TrayAction::NewFolderBox => create_new_folder_box_interactive(hwnd),
                            TrayAction::NewShortcutBox => create_new_shortcut_box(),
                            TrayAction::ToggleBoxes => {
                                with_app_mut(|app| app.toggle_boxes_visible());
                            }
                            TrayAction::ToggleDock => {
                                with_app_mut(|app| {
                                    app.dock.toggle_visible(&app.gpu, &app.config);
                                    app.sync_taskbar_poll_timer();
                                });
                            }
                            TrayAction::DockResetPosition => {
                                with_app_mut(|app| {
                                    app.config.dock.position_mode =
                                        crate::config::DockPositionMode::FollowTaskbar;
                                    app.config.dock.custom_x = None;
                                    app.config.dock.custom_y = None;
                                    app.config.dock.position_locked = true;
                                    let _ = app.save_config_now();
                                    app.dock.snap_to_target_layout(&app.gpu, &app.config);
                                    app.dock.update_z_order(&app.config);
                                    app.sync_taskbar_poll_timer();
                                });
                            }
                            TrayAction::DockToggleTopmost => {
                                with_app_mut(|app| {
                                    app.config.dock.always_on_top = !app.config.dock.always_on_top;
                                    let _ = app.save_config_now();
                                    app.dock.update_z_order(&app.config);
                                    if !app.config.dock.always_on_top {
                                        app.sync_desktop_layer_z_order(true);
                                    }
                                });
                            }
                            TrayAction::DockToggleLock => {
                                with_app_mut(|app| {
                                    app.config.dock.position_locked =
                                        !app.config.dock.position_locked;
                                    let _ = app.save_config_now();
                                    app.dock.relayout_and_render(&app.gpu, &app.config);
                                });
                            }
                            TrayAction::ToggleClock => {
                                mutate_clock(|c| c.enabled = !c.enabled);
                            }
                            TrayAction::ToggleRecycleBin => {
                                with_app_mut(|app| {
                                    let next = !app.config.show_recycle_bin;
                                    app.set_recycle_bin_visible(next);
                                });
                            }
                            TrayAction::CollapseAllBoxes => {
                                with_app_mut(|app| app.set_all_boxes_collapsed(true));
                            }
                            TrayAction::ExpandAllBoxes => {
                                with_app_mut(|app| app.set_all_boxes_collapsed(false));
                            }
                            TrayAction::OpenConfigDir => {
                                let dir = config_dir();
                                let _ = std::fs::create_dir_all(&dir);
                                shell_open(&dir.to_string_lossy(), "");
                            }
                            TrayAction::RefreshAll => {
                                with_app_mut(|app| {
                                    app.refresh_dock_windows();
                                    app.refresh_all_boxes();
                                });
                            }
                            TrayAction::ToggleAutostart => {
                                let cur = is_autostart_enabled();
                                let enable = !cur;
                                if let Err(e) = set_autostart(enable) {
                                    let action = if enable { "开启" } else { "关闭" };
                                    info_dialog(
                                        hwnd,
                                        "开机自启设置失败",
                                        &format!("无法{}开机自启：\n{}", action, e),
                                    );
                                }
                            }
                            TrayAction::Exit => {
                                let (saved_ok, last_err) = with_app_mut(|app| {
                                    let ok = app.flush_config_if_dirty();
                                    (ok, app.last_config_save_error().map(str::to_string))
                                })
                                .unwrap_or((true, None));
                                if !saved_ok {
                                    let detail = last_err
                                        .map(|e| format!("\n\n错误详情：{}", e))
                                        .unwrap_or_default();
                                    if !confirm_dialog(
                                        hwnd,
                                        "未保存的配置修改",
                                        &format!(
                                            "配置未能成功写入磁盘（可能被占用或无权限）。{}\n\n确定仍要退出并可能丢失最近的修改吗？",
                                            detail
                                        ),
                                    ) {
                                        return LRESULT(0);
                                    }
                                }
                                // 安全退出前：仅当程序曾隐藏系统原生桌面图标时，带重试恢复（不触发多余 Z-Order 重排）
                                restore_native_desktop_icons_on_exit(hwnd);
                                with_app_mut(|app| {
                                    for mut w in app._desktop_watchers.drain(..) {
                                        w.stop();
                                    }
                                    for bx in &mut app.boxes {
                                        bx.stop_watcher();
                                    }
                                    app.tracker.stop();
                                    app.config_saver.stop();
                                    if let Some(pn) = app.power_notify.take() {
                                        let _ = UnregisterPowerSettingNotification(pn);
                                    }
                                });
                                let _ = WTSUnRegisterSessionNotification(hwnd);
                                let _ = DestroyWindow(hwnd);
                            }
                            TrayAction::None => {}
                        }
                    }
                } else if ev == WM_LBUTTONUP {
                    with_app_mut(|app| {
                        app.sync_desktop_layer_z_order(true);
                        app.dock.update_z_order(&app.config);
                    });
                } else if ev == WM_LBUTTONDBLCLK {
                    with_app_mut(|app| app.toggle_boxes_visible());
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(hwnd, TIMER_DEBOUNCE_WINDOWS);
                let _ = KillTimer(hwnd, TIMER_DEBOUNCE_FOLDERS);
                let _ = KillTimer(hwnd, TIMER_DEBOUNCE_CONFIG_SAVE);
                let _ = KillTimer(hwnd, TIMER_ZORDER_RECHECK);
                let _ = KillTimer(hwnd, TIMER_ZORDER_RECHECK_LATE);
                let _ = KillTimer(hwnd, TIMER_PRUNE_GRACE);
                let _ = KillTimer(hwnd, TIMER_FULLSCREEN_WATCH);
                let _ = KillTimer(hwnd, TIMER_TASKBAR_POLL);
                let _ = KillTimer(hwnd, TIMER_IDLE_TRIM);
                let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
                let _ = KillTimer(hwnd, TIMER_SELECTION_WATCH);
                let _ = KillTimer(hwnd, TIMER_HEADER_TIP_DELAY);
                with_app_mut(|app| {
                    if let Some(pn) = app.power_notify.take() {
                        let _ = UnregisterPowerSettingNotification(pn);
                    }
                    app.config_saver.stop();
                });
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

fn show_error_dialog(msg: &str) {
    let title = to_wide("澄格 ClearDesk 启动失败");
    let body = to_wide(msg);
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn run() -> Result<(), String> {
    if std::env::args().any(|a| a.eq_ignore_ascii_case("--restore-desktop-icons")) {
        set_desktop_icons_visible(true);
        return Ok(());
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ole = OleGuard::init();
        enable_dark_menus();
        install_crash_recovery_hooks();

        let mutex_name = to_wide("Local\\RustDeskShellSingleInstanceV1");
        let _mutex = OwnedHandle(
            CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr()))
                .map_err(|e| format!("CreateMutexW 失败: {:?}", e))?,
        );
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let cls = to_wide(COORD_CLASS_NAME);
            if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
                if !existing.0.is_null() {
                    let _ = PostMessageW(existing, WM_APP_WAKE_INSTANCE, WPARAM(0), LPARAM(0));
                }
            }
            return Ok(());
        }

        TASKBAR_CREATED_MSG.store(register_taskbar_created_msg(), Ordering::Relaxed);
        let coord_hwnd = create_coordinator_window()?;
        let _ = WTSRegisterSessionNotification(coord_hwnd, NOTIFY_FOR_THIS_SESSION);
        let power_notify = RegisterPowerSettingNotification(
            windows::Win32::Foundation::HANDLE(coord_hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
        .ok();

        let gpu = GpuContext::new()?;
        gpu.set_notify_hwnd(coord_hwnd);
        let config_saver = AsyncConfigSaver::start(coord_hwnd);
        let load_report = AppConfig::load_or_create_with_warning();
        let mut config = load_report.config;
        let is_first_run = load_report.created_fresh;
        if let Some(warn) = load_report.warning {
            info_dialog(coord_hwnd, "澄格 ClearDesk 配置提醒", &warn);
        }
        // 新机首次冷启动（无历史配置且无备份）：自动执行一次零移动一键整理，开箱即整齐
        if is_first_run {
            let init_dpi = get_window_dpi(coord_hwnd);
            let _ = organize_desktop_virtual(&mut config, init_dpi);
        }
        HID_NATIVE_ICONS.store(config.hid_native_desktop_icons, Ordering::Release);
        let migrated_store_pins = migrate_windowsapps_pins(&mut config);
        prune_missing_desktop_group_items(&mut config);
        if config.show_recycle_bin && !has_recycle_bin_anywhere(&config) {
            let (rx, ry) = compute_default_recycle_bin_pos(&config);
            config.free_icons.push(FreeIconConfig {
                id: RECYCLE_BIN_ICON_ID.to_string(),
                target: RECYCLE_BIN_TARGET.to_string(),
                x: rx,
                y: ry,
            });
            let _ = config.save();
        } else if migrated_store_pins {
            let _ = config.save();
        }

        let mut icons = IconPool::new(get_window_dpi(coord_hwnd));
        let tracker = WindowTracker::start(coord_hwnd);
        let running = tracker.snapshot();

        let dock = DockWindow::create(&gpu, coord_hwnd, &config, &running, &mut icons)?;
        let clock = DesktopClockWindow::create(&gpu, &config.clock)?;
        let guides = AlignGuideOverlay::create()?;
        let drag_ghost = DragGhostOverlay::create()?;
        let header_tip = HeaderTooltip::create()?;

        let mut desktop_watchers = Vec::new();
        for dir in desktop_dirs() {
            if let Some(w) = FolderWatcher::start(
                &dir.to_string_lossy(),
                coord_hwnd,
                WM_APP_FOLDER_CHANGED,
                DESKTOP_WATCHER_TAG,
                false,
            ) {
                desktop_watchers.push(w);
            }
        }

        let mut boxes = Vec::new();
        for bcfg in &config.boxes {
            if let Ok(bx) =
                DesktopBoxWindow::create(&gpu, coord_hwnd, bcfg, &config, &mut icons, true)
            {
                boxes.push(bx);
            }
        }

        let mut free_icons = Vec::new();
        for fcfg in &config.free_icons {
            let should_vis = free_icon_should_be_visible(
                true,
                config.show_recycle_bin,
                is_recycle_bin_target(&fcfg.target),
                if is_recycle_bin_target(&fcfg.target) {
                    true
                } else {
                    path_entry_exists_or_volume_offline(&fcfg.target)
                },
            );
            if let Ok(win) = FreeDesktopIconWindow::create(&gpu, fcfg, &mut icons, should_vis) {
                free_icons.push(win);
            }
        }

        let tray = TrayIcon::new(coord_hwnd)?;
        let need_tray_retry = !tray.is_registered();
        let saved_layout_at = LayoutSnapshot::load_default()
            .ok()
            .flatten()
            .map(|s| s.saved_at);

        let initial_desktop_paths: HashSet<String> = scan_desktop_entry_paths()
            .into_iter()
            .map(|p| normalize_path(&p.to_string_lossy()))
            .collect();

        let taskbar_auto_hide = is_taskbar_auto_hide_enabled()
            && config.dock.position_mode == DockPositionMode::FollowTaskbar;

        APP.with(|cell| {
            *cell.borrow_mut() = Some(AppRuntime {
                coord_hwnd,
                gpu,
                config,
                icons,
                tracker,
                dock,
                clock,
                boxes,
                free_icons,
                guides,
                drag_ghost,
                header_tip,
                saved_layout_at,
                selection_watch: SelectionWatch::default(),
                known_desktop_paths: initial_desktop_paths,
                pending_folder_tags: HashSet::new(),
                missing_since: HashMap::new(),
                config_save: ConfigSaveTracker::default(),
                config_saver,
                latest_async_save_gen: 0,
                pending_windows_full: false,
                power_notify,
                gpu_recovering: false,
                taskbar_poll_active: taskbar_auto_hide,
                session_paused: false,
                fullscreen_paused: false,
                boxes_elevated: false,
                boxes_visible: true,
                _desktop_watchers: desktop_watchers,
                tray,
            });
        });

        let auto_hide_native =
            with_app_mut(|app| should_auto_hide_native_icons_on_startup(has_organized_boxes(&app.config), app.boxes.len()))
                .unwrap_or(false);
        if auto_hide_native && is_desktop_icons_visible() {
            let _ = apply_native_desktop_icons_visible(false);
        }
        with_app_mut(|app| {
            app.sync_desktop_layer_z_order(true);
            app.schedule_zorder_recheck();
        });

        if need_tray_retry {
            TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
            SetTimer(coord_hwnd, TIMER_TRAY_RETRY, 1500, None);
        }
        if taskbar_auto_hide {
            SetTimer(coord_hwnd, TIMER_TASKBAR_POLL, 180, None);
        }
        SetTimer(coord_hwnd, TIMER_IDLE_TRIM, 2800, None);

        if is_first_run && !is_autostart_enabled() {
            let enable = confirm_dialog(
                coord_hwnd,
                "欢迎使用 澄格 ClearDesk",
                "已为你自动完成首次桌面整理（所有原文件位置 100% 不变），并已隐藏系统原生桌面图标以免重复显示。\n\n是否开启「开机自动启动」？\n（提示：建议先把 ClearDesk.exe 放到固定文件夹再开启；退出或关机时会自动恢复系统原生桌面图标）",
            );
            if enable {
                if let Err(e) = set_autostart(true) {
                    info_dialog(
                        coord_hwnd,
                        "开启开机自启失败",
                        &format!("未能开启开机自启（可稍后在右下角托盘菜单手动开启）：\n{}", e),
                    );
                }
            }
            with_app_mut(|app| {
                app.sync_desktop_layer_z_order(true);
                app.schedule_zorder_recheck();
            });
        } else if let Some(legacy_cmd) = detect_legacy_autostart_target() {
            let migrate = confirm_dialog(
                coord_hwnd,
                "迁移旧版开机自启项",
                &format!(
                    "检测到旧版开机自启项（RustDeskShell）仍指向同目录的旧程序：\n{}\n\n若不迁移，下次重启可能会先启动旧版程序。\n是否立即将其迁移为当前新版「澄格 ClearDesk」？",
                    legacy_cmd
                ),
            );
            if migrate {
                if let Err(e) = set_autostart(true) {
                    info_dialog(
                        coord_hwnd,
                        "迁移开机自启失败",
                        &format!("未能迁移开机自启项（旧项保持原状）：\n{}", e),
                    );
                }
            }
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 兜底冲刷与有序析构
        with_app_mut(|app| {
            app.flush_config_if_dirty();
            app.config_saver.stop();
            if let Some(pn) = app.power_notify.take() {
                let _ = UnregisterPowerSettingNotification(pn);
            }
            for mut w in app._desktop_watchers.drain(..) {
                w.stop();
            }
            for bx in &mut app.boxes {
                bx.stop_watcher();
            }
            app.tracker.stop();
        });
        APP.with(|cell| {
            *cell.borrow_mut() = None;
        });
        Ok(())
    }
}

fn main() {
    if let Err(err) = run() {
        show_error_dialog(&err);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::zorder::is_desktop_covering_window;

    #[test]
    fn selection_clears_after_5s_idle_and_resets_on_touch() {
        let t0 = Instant::now();
        let mut sw = SelectionWatch::default();
        sw.arm(100, t0, 200, true);

        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(50), false, true, false, true, 200),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(
                t0 + Duration::from_millis(4_900),
                false,
                false,
                false,
                false,
                200
            ),
            SelectionPollOutcome::Keep
        );

        let t_touch = t0 + Duration::from_millis(4_900);
        sw.touch(t_touch, 200, false);
        assert_eq!(
            sw.evaluate_poll(
                t_touch + Duration::from_millis(4_000),
                false,
                false,
                false,
                false,
                200
            ),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(
                t_touch + Duration::from_millis(SELECTION_AUTO_CLEAR_MS),
                false,
                false,
                false,
                false,
                200
            ),
            SelectionPollOutcome::Clear
        );
    }

    #[test]
    fn selection_clears_immediately_on_outside_click_including_fast_tap() {
        let t0 = Instant::now();
        let mut sw = SelectionWatch::default();
        sw.arm(100, t0, 200, true);

        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(30), false, true, false, false, 200),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(60), false, false, false, false, 200),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(120), false, true, true, true, 200),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(160), false, false, false, true, 200),
            SelectionPollOutcome::Keep
        );
        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(220), false, false, true, false, 200),
            SelectionPollOutcome::Clear
        );
    }

    #[test]
    fn selection_survives_drag_and_context_menu_pause_and_clears_on_fg_switch() {
        let t0 = Instant::now();
        let mut sw = SelectionWatch::default();
        sw.arm(100, t0, 200, false);

        assert_eq!(
            sw.evaluate_poll(
                t0 + Duration::from_secs(10),
                true,
                true,
                false,
                false,
                200
            ),
            SelectionPollOutcome::Keep
        );

        sw.pause();
        assert_eq!(
            sw.evaluate_poll(
                t0 + Duration::from_secs(20),
                false,
                true,
                true,
                false,
                300
            ),
            SelectionPollOutcome::Keep
        );
        let t_resume = t0 + Duration::from_secs(20);
        sw.resume(t_resume, 300, false);
        assert_eq!(
            sw.evaluate_poll(
                t_resume + Duration::from_secs(2),
                false,
                false,
                false,
                false,
                300
            ),
            SelectionPollOutcome::Keep
        );

        assert_eq!(
            sw.evaluate_poll(
                t_resume + Duration::from_secs(3),
                false,
                false,
                false,
                false,
                999
            ),
            SelectionPollOutcome::Clear
        );
    }

    #[test]
    fn desktop_new_item_detector_matches_default_new_names_without_false_triggers() {
        assert!(is_default_windows_new_item_name("新建文件夹"));
        assert!(is_default_windows_new_item_name("新建文件夹 (2)"));
        assert!(is_default_windows_new_item_name("新建 文本文档.txt"));
        assert!(is_default_windows_new_item_name("新建文本文档 (3).txt"));
        assert!(is_default_windows_new_item_name(
            "新建 Microsoft Word 文档.docx"
        ));
        assert!(is_default_windows_new_item_name("New folder"));
        assert!(is_default_windows_new_item_name("New Text Document (2).txt"));
        assert!(!is_default_windows_new_item_name("开题报告.docx"));
        assert!(!is_default_windows_new_item_name("新建项目计划.pdf"));
        assert!(!is_default_windows_new_item_name("新建 方案.docx"));
        assert!(!is_default_windows_new_item_name("New York.pdf"));
        assert!(!is_default_windows_new_item_name("New Project.zip"));

        let prev: HashSet<String> = [normalize_path(r"C:\Users\demo\Desktop\old.txt")]
            .into_iter()
            .collect();
        let single_new = vec![
            PathBuf::from(r"C:\Users\demo\Desktop\old.txt"),
            PathBuf::from(r"C:\Users\demo\Desktop\新建文件夹 (2)"),
        ];
        assert_eq!(
            detect_desktop_new_item_for_inline_rename(&prev, &single_new, true),
            Some(PathBuf::from(r"C:\Users\demo\Desktop\新建文件夹 (2)"))
        );
        assert_eq!(
            detect_desktop_new_item_for_inline_rename(&prev, &single_new, false),
            None
        );
        let batch_new = vec![
            PathBuf::from(r"C:\Users\demo\Desktop\old.txt"),
            PathBuf::from(r"C:\Users\demo\Desktop\新建文件夹"),
            PathBuf::from(r"C:\Users\demo\Desktop\新建 文本文档.txt"),
        ];
        assert_eq!(
            detect_desktop_new_item_for_inline_rename(&prev, &batch_new, true),
            None
        );
    }

    #[test]
    fn gpu_composition_surface_smoke_draw_resize_and_drop() {
        let gpu = GpuContext::new().expect("GpuContext 初始化失败");
        let mut overlay =
            LazyOverlayWindow::create("RustDeskSmokeCompClass", "SmokeComp").expect("浮层创建失败");
        overlay.show_and_draw(&gpu, 0, 0, 120, 80, |canvas| {
            canvas.draw_glass_panel(
                120.0,
                80.0,
                96.0,
                Rgba::new(0.1, 0.14, 0.2, 0.4),
                Rgba::new(0.05, 0.08, 0.12, 0.5),
            );
        });
        overlay.show_and_draw(&gpu, 10, 10, 200, 120, |canvas| {
            canvas.fill_rounded_rect(
                D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: 200.0,
                    bottom: 120.0,
                },
                8.0,
                Rgba::white(0.2),
            );
        });
        assert!(!gpu.is_device_lost(), "SwapChain 表面绘制不应触发设备丢失");
        overlay.hide();
    }

    #[test]
    fn selection_watch_supports_multi_owner_cross_box_focus_and_removal() {
        let t0 = Instant::now();
        let mut sw = SelectionWatch::default();
        sw.arm(101, t0, 200, true);
        sw.add_owner(102, t0 + Duration::from_millis(50), 200, true);
        assert_eq!(sw.owner_hwnds.len(), 2);

        // 切到同组内任一窗口（102）不应误清多选
        assert_eq!(
            sw.evaluate_poll(t0 + Duration::from_millis(120), false, false, false, true, 102),
            SelectionPollOutcome::Keep
        );
        // 移除一个 owner 后仍保留另一个
        sw.remove_owner(101);
        assert!(sw.owner_hwnds.contains(&102));
        sw.remove_owner(102);
        assert!(sw.owner_hwnds.is_empty());
    }

    #[test]
    fn activate_desktop_window_grants_keyboard_focus_despite_noactivate() {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
        use windows::Win32::UI::WindowsAndMessaging::{
            ShowWindow, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use crate::win32_raii::{activate_desktop_window, handle_desktop_z_order_changing, OwnedHwnd};

        unsafe extern "system" fn test_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            if msg == windows::Win32::UI::WindowsAndMessaging::WM_WINDOWPOSCHANGING {
                return handle_desktop_z_order_changing(hwnd, lp);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }

        register_window_class("RustDeskFocusTestCls", Some(test_proc), Default::default(), false);
        let hwnd = unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let cls = to_wide("RustDeskFocusTestCls");
            let raw = CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(WS_POPUP.0),
                -2000,
                -2000,
                100,
                100,
                None,
                None,
                hinst,
                None,
            )
            .unwrap();
            let _ = ShowWindow(raw, SW_SHOWNOACTIVATE);
            OwnedHwnd(raw)
        };
        activate_desktop_window(hwnd.get());
        let focused = unsafe { GetFocus() };
        assert_eq!(
            focused,
            hwnd.get(),
            "调用 activate_desktop_window 后 WS_EX_NOACTIVATE 窗口应获得真实键盘焦点"
        );
    }

    #[test]
    fn mixed_delete_plan_and_label_cover_both_shortcut_and_disk_items() {
        let shortcut_ids: HashSet<String> = ["short-1".to_string()].into_iter().collect();
        let items = vec![
            (Some("short-1".to_string()), r"D:\Docs\Link.txt".to_string()),
            (Some("org-files".to_string()), r"C:\Users\demo\Desktop\Real.txt".to_string()),
        ];
        let plan = build_delete_plan(&items, &shortcut_ids);
        assert_eq!(plan.shortcut_removals.len(), 1);
        assert_eq!(plan.disk_targets.len(), 1);
        let label = format_delete_menu_label(&plan);
        assert!(label.contains("移除 1 个快捷入口"));
        assert!(label.contains("回收 1 个原文件"));
        let confirm = format_mixed_delete_confirm(&plan);
        assert!(confirm.contains(r"C:\Users\demo\Desktop\Real.txt"));
    }

    #[test]
    fn batch_free_icon_positions_spread_in_corner_without_overlapping() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1536,
            bottom: 960,
        };
        let slots = compute_batch_free_icon_positions(mon, 912, 84, 96, 96, 106, 1500, 880, 6, &[]);
        assert_eq!(slots.len(), 6);
        let uniq: HashSet<(i32, i32)> = slots.iter().copied().collect();
        assert_eq!(uniq.len(), 6, "6 个图标放到右下角不应重叠到同一坐标: {slots:?}");
        for &(x, y) in &slots {
            assert!((0..=1536 - 84).contains(&x));
            assert!((0..=912 - 96).contains(&y));
        }

        // 大批量非原点落点：3072x1920 屏幕、152x172 图标、176x192 步长，从 (152, 132) 放 153 项应全部无重叠
        let hi_mon = RECT {
            left: 0,
            top: 0,
            right: 3072,
            bottom: 1920,
        };
        let hi_slots =
            compute_batch_free_icon_positions(hi_mon, 1920, 152, 172, 176, 192, 152, 132, 153, &[]);
        assert_eq!(hi_slots.len(), 153);
        let hi_uniq: HashSet<(i32, i32)> = hi_slots.iter().copied().collect();
        assert_eq!(hi_uniq.len(), 153, "153 项从非原点摆放也不得出现坐标重叠");
    }

    #[test]
    fn free_icon_capacity_check_allows_256_and_rejects_257() {
        let existing: Vec<FreeIconConfig> = (0..255)
            .map(|i| FreeIconConfig {
                id: format!("free-{}", i),
                target: format!(r"C:\Temp\f_{}.txt", i),
                x: 0,
                y: 0,
            })
            .collect();
        assert!(check_free_icon_capacity(&existing, &[normalize_path(r"C:\Temp\f_255.txt")]).is_ok());
        assert!(check_free_icon_capacity(
            &existing,
            &[
                normalize_path(r"C:\Temp\f_255.txt"),
                normalize_path(r"C:\Temp\f_256.txt"),
            ]
        )
        .is_err());
        // 移动已有自由图标（净新增为 0）在已满 256 时依然允许
        let full: Vec<FreeIconConfig> = (0..MAX_FREE_ICONS_COUNT)
            .map(|i| FreeIconConfig {
                id: format!("free-{}", i),
                target: format!(r"C:\Temp\f_{}.txt", i),
                x: 0,
                y: 0,
            })
            .collect();
        assert!(check_free_icon_capacity(&full, &[normalize_path(r"C:\Temp\f_0.txt")]).is_ok());
        assert!(check_free_icon_capacity(&full, &[normalize_path(r"C:\Temp\brand_new.txt")]).is_err());
    }

    #[test]
    fn immediate_save_failure_sets_dirty_blocks_exit_and_recovers_after_unlock() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!(
            "cleardesk_save_tracker_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");

        let mut cfg = AppConfig::default();
        cfg.boxes[0].opacity = 15;
        cfg.save_to_path(&cfg_path).unwrap();

        // 以无共享独占模式打开 config.json，阻止 MoveFileExW 替换
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&cfg_path)
            .unwrap();

        let mut tracker = ConfigSaveTracker::default();
        cfg.boxes[0].opacity = 40;
        let first_err = tracker.save_now_to_path(&cfg, &cfg_path);
        assert!(first_err.is_err());
        assert!(tracker.dirty, "立即保存失败必须标记 dirty");
        assert_eq!(tracker.retries, 1);
        assert!(tracker.last_error.is_some());

        // 持续锁定时退出前检查必须返回失败（拦截退出）
        assert!(tracker.flush_if_dirty_to_path(&cfg, &cfg_path).is_err());
        assert!(tracker.dirty);

        // 释放文件锁后刷新，应成功写回 40 并清除 dirty 与重试计数
        drop(lock_file);
        assert!(tracker.flush_if_dirty_to_path(&cfg, &cfg_path).is_ok());
        assert!(!tracker.dirty);
        assert_eq!(tracker.retries, 0);
        assert!(tracker.last_error.is_none());

        let reloaded = AppConfig::load_from_path(&cfg_path);
        assert_eq!(reloaded.config.boxes[0].opacity, 40);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_auto_hide_only_runs_when_organized_boxes_actually_created() {
        assert!(!should_auto_hide_native_icons_on_startup(false, 2));
        assert!(!should_auto_hide_native_icons_on_startup(true, 0));
        assert!(should_auto_hide_native_icons_on_startup(true, 4));
    }

    #[test]
    fn free_icon_visibility_hides_missing_files_and_respects_recycle_toggle() {
        assert!(free_icon_should_be_visible(true, true, false, true));
        assert!(!free_icon_should_be_visible(true, true, false, false));
        assert!(!free_icon_should_be_visible(false, true, false, true));
        assert!(free_icon_should_be_visible(true, true, true, false));
        assert!(!free_icon_should_be_visible(true, false, true, true));
        assert!(!free_icon_should_be_visible(false, true, true, true));
    }

    #[test]
    fn default_recycle_bin_pos_avoids_occupied_left_bottom_corner() {
        let occupied = [(0, 0, 200, 900)];
        let (x, y) = compute_default_recycle_bin_pos_in_bounds(1536, 960, &occupied);
        assert!(x >= 200);
        assert!(y >= 20);
    }

    #[test]
    fn recycle_bin_detection_and_delete_plan_protect_virtual_item() {
        let mut cfg = AppConfig::default();
        assert!(!has_recycle_bin_anywhere(&cfg));
        cfg.boxes[0].mode = BoxMode::DesktopGroup;
        cfg.boxes[0].items.push(ShortcutEntry {
            name: "回收站".to_string(),
            target: RECYCLE_BIN_TARGET.to_string(),
        });
        assert!(has_recycle_bin_anywhere(&cfg));

        let shortcut_ids = HashSet::new();
        let plan = build_delete_plan(
            &[(Some("org-apps".to_string()), RECYCLE_BIN_TARGET.to_string())],
            &shortcut_ids,
        );
        assert!(plan.disk_targets.is_empty());
        assert!(plan.shortcut_removals.is_empty());
    }

    #[test]
    fn desktop_layer_window_stays_above_wallpaper_host() {
        use windows::Win32::UI::WindowsAndMessaging::{
            ShowWindow, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use crate::win32::place_window_in_desktop_layer_rect;
        use crate::win32_raii::{handle_desktop_z_order_changing, OwnedHwnd};

        unsafe extern "system" fn z_test_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            if msg == windows::Win32::UI::WindowsAndMessaging::WM_WINDOWPOSCHANGING {
                return handle_desktop_z_order_changing(hwnd, lp);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }

        register_window_class("RustDeskZOrderTestCls", Some(z_test_proc), Default::default(), false);
        let hwnd = unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let cls = to_wide("RustDeskZOrderTestCls");
            let raw = CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(WS_POPUP.0),
                -2000,
                -2000,
                120,
                120,
                None,
                None,
                hinst,
                None,
            )
            .unwrap();
            OwnedHwnd(raw)
        };
        place_window_in_desktop_layer_rect(hwnd.get(), -2000, -2000, 120, 120);
        unsafe {
            let _ = ShowWindow(hwnd.get(), SW_SHOWNOACTIVATE);
        }
        assert!(
            !is_desktop_covering_window(hwnd.get()),
            "通过 place_window_in_desktop_layer_rect 放置的桌面层窗口绝不得被 Progman/WorkerW 覆盖"
        );
    }
}
