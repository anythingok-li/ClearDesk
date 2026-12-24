mod layout_render;
mod matcher;
mod menu;
mod wnd_proc;

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, VK_SHIFT};
use windows::Win32::UI::Shell::DragAcceptFiles;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, KillTimer, SetTimer, SetWindowPos, ShowWindow,
    CS_HREDRAW, CS_VREDRAW, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, WS_CLIPCHILDREN, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::app_msg::{TIMER_DOCK_ANIM, TIMER_DOCK_DEMOTE_Z};
use crate::config::{AppConfig, DockPositionMode};
use crate::d2d::{GpuContext, Rgba, WindowSurface};
use crate::icon::IconPool;
use crate::tracker::RunningWindow;
use crate::ui::overlay::LazyOverlayWindow;
use crate::util::{display_name_from_path, normalize_path, reorder_vec_item};
use crate::win32::{
    configure_transparent_window, get_window_dpi, is_shell_menu_or_search_foreground,
    is_window_topmost, lowest_visible_external_app_above_desktop_cached, place_window_at_z_anchor,
    primary_monitor_and_dock_bottom, primary_monitor_taskbar_metrics, scale_f32, scale_i32,
    show_window_at_z_anchor, to_wide, unscale_i32,
};
use crate::win32_raii::{register_window_class, track_mouse_leave, OwnedHwnd};

use layout_render::compute_dock_origin;
use matcher::{
    compute_pin_match_info, compute_single_hover_targets_2d, match_pinned_windows, PinMatchInfo,
};
use wnd_proc::dock_wnd_proc;

const DOCK_CLASS_NAME: &str = "RustDeskGlassDockClass";
const TIP_CLASS_NAME: &str = "RustDeskDockTooltipClass";
const DRAG_START_DIP: f32 = 10.0;
const TEAR_OFF_UP_DIP: f32 = 48.0;

enum DockDragState {
    Icon {
        pinned_index: usize,
        start_screen_x: i32,
        start_screen_y: i32,
        cur_screen_x: i32,
        cur_screen_y: i32,
        active: bool,
        tear_off_ready: bool,
        order_changed: bool,
    },
    Panel {
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_win_x: i32,
        start_win_y: i32,
        moved: bool,
    },
}

enum DockClickAction {
    None,
    Launch {
        target: String,
        args: String,
    },
    FocusWindows {
        windows: Vec<RunningWindow>,
        fallback_target: Option<(String, String)>,
    },
    SaveAndRefresh,
    SaveOnly,
}

#[derive(Clone, Copy, Default)]
struct DockLayoutMetrics {
    win_w: f32,
    win_h: f32,
    base_icon: f32,
    spacing: f32,
    sep_w: f32,
    max_scale: f32,
    center_y: f32,
    panel_top: f32,
}

#[derive(Clone)]
pub struct DockItem {
    pub id: String,
    pub label: String,
    pub target: Option<String>,
    pub args: String,
    pub pinned_index: Option<usize>,
    pub windows: Vec<RunningWindow>,
    /// 仅包含精确匹配（可安全用于关闭窗口与强制结束进程）的窗口句柄集合
    pub exact_window_hwnds: HashSet<isize>,
    pub icon: Option<ID2D1Bitmap1>,
    pub cur_scale: f32,
    pub target_scale: f32,
}

impl DockItem {
    pub fn has_foreground(&self) -> bool {
        self.windows.iter().any(|w| w.is_foreground && !w.is_minimized)
    }

    pub fn is_running(&self) -> bool {
        !self.windows.is_empty()
    }

    pub fn closable_windows(&self) -> Vec<&RunningWindow> {
        self.windows
            .iter()
            .filter(|w| self.exact_window_hwnds.contains(&(w.hwnd.0 as isize)))
            .collect()
    }
}

/// Dock Tooltip（复用 `LazyOverlayWindow`；60fps 悬停动画中文本不变时仅 `move_to`，零 D2D 重绘）
struct DockTooltip {
    overlay: LazyOverlayWindow,
    text_fmt: IDWriteTextFormat,
    last_text: String,
    last_danger: bool,
    win_w: i32,
    win_h: i32,
}

impl DockTooltip {
    fn create(gpu: &GpuContext, dpi: f32) -> Result<Self, String> {
        let overlay = LazyOverlayWindow::create(TIP_CLASS_NAME, "DockTooltip")?;
        let text_fmt = gpu.create_text_format(scale_f32(12.0, dpi), true, true, true, false)?;
        Ok(Self {
            overlay,
            text_fmt,
            last_text: String::new(),
            last_danger: false,
            win_w: 0,
            win_h: 0,
        })
    }

    fn update_dpi(&mut self, gpu: &GpuContext, dpi: f32) {
        if let Ok(fmt) = gpu.create_text_format(scale_f32(12.0, dpi), true, true, true, false) {
            self.text_fmt = fmt;
        }
        self.last_text.clear();
    }

    fn show_at(
        &mut self,
        gpu: &GpuContext,
        text: &str,
        center_x: i32,
        bottom_y: i32,
        dpi: f32,
        danger: bool,
    ) {
        let (rc_mon, _) = primary_monitor_and_dock_bottom();
        if self.overlay.is_visible() && self.last_text == text && self.last_danger == danger {
            let x = (center_x - self.win_w / 2).clamp(rc_mon.left + 8, rc_mon.right - self.win_w - 8);
            let y = (bottom_y - self.win_h).max(rc_mon.top + 8);
            self.overlay.move_to(x, y);
            return;
        }

        let max_w = scale_f32(if danger { 290.0 } else { 220.0 }, dpi);
        let measured = gpu.measure_text_width(text, &self.text_fmt, max_w);
        let pad_x = scale_f32(11.0, dpi);
        let win_w = (measured + pad_x * 2.0)
            .clamp(scale_f32(48.0, dpi), max_w + pad_x * 2.0)
            .ceil() as i32;
        let win_h = scale_i32(26, dpi);
        let x = (center_x - win_w / 2).clamp(rc_mon.left + 8, rc_mon.right - win_w - 8);
        let y = (bottom_y - win_h).max(rc_mon.top + 8);

        self.last_text = text.to_string();
        self.last_danger = danger;
        self.win_w = win_w;
        self.win_h = win_h;

        let fmt = &self.text_fmt;
        self.overlay
            .show_and_draw(gpu, x, y, win_w as u32, win_h as u32, |canvas| {
                let (top_c, bot_c) = if danger {
                    (
                        Rgba::new(0.64, 0.16, 0.19, 0.88),
                        Rgba::new(0.48, 0.10, 0.13, 0.92),
                    )
                } else {
                    (
                        Rgba::new(0.14, 0.16, 0.20, 0.62),
                        Rgba::new(0.08, 0.09, 0.12, 0.74),
                    )
                };
                canvas.draw_glass_panel(win_w as f32, win_h as f32, dpi, top_c, bot_c);
                canvas.draw_text(
                    text,
                    fmt,
                    D2D_RECT_F {
                        left: pad_x * 0.5,
                        top: 0.0,
                        right: win_w as f32 - pad_x * 0.5,
                        bottom: win_h as f32,
                    },
                    Rgba::new(0.97, 0.98, 1.0, 0.98),
                );
            });
    }

    fn hide(&mut self) {
        self.last_text.clear();
        self.overlay.hide();
    }

    fn release_surface_if_hidden(&mut self) -> bool {
        self.overlay.release_surface_if_hidden()
    }

    fn release_surface_now(&mut self) {
        self.last_text.clear();
        self.overlay.release_surface_now();
    }
}

pub struct DockWindow {
    pub hwnd: HWND,
    pub coord_hwnd: HWND,
    surface: Option<WindowSurface>,
    empty_fmt: IDWriteTextFormat,
    tooltip: DockTooltip,
    pin_match_cache: HashMap<(String, Option<String>), PinMatchInfo>,
    items: Vec<DockItem>,
    separator_after: Option<usize>,
    last_items_sig: u64,
    dpi: f32,
    mouse_in: bool,
    mouse_x: f32,
    mouse_y: f32,
    hovered_idx: Option<usize>,
    animating: bool,
    last_anim_tick: Option<Instant>,
    drag_render_dirty: bool,
    context_menu_open: bool,
    fullscreen_active: bool,
    middle_down_item_id: Option<String>,
    visible: bool,
    is_topmost_now: bool,
    taskbar_popped_now: bool,
    win_x: i32,
    win_w: i32,
    win_h: i32,
    cur_y: f32,
    target_y: f32,
    y_initialized: bool,
    layout: DockLayoutMetrics,
    item_rects: Vec<D2D_RECT_F>,
    drag: Option<DockDragState>,
}

impl DockWindow {
    pub fn register_class() {
        register_window_class(
            DOCK_CLASS_NAME,
            Some(dock_wnd_proc),
            CS_HREDRAW | CS_VREDRAW,
            true,
        );
    }

    pub fn create(
        gpu: &GpuContext,
        coord_hwnd: HWND,
        cfg: &AppConfig,
        running: &[RunningWindow],
        icons: &mut IconPool,
    ) -> Result<Self, String> {
        Self::register_class();
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide(DOCK_CLASS_NAME);
            let title = to_wide("ClearDesk Dock");
            let hwnd_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN,
                    100,
                    100,
                    320,
                    72,
                    None,
                    None,
                    hinst,
                    None,
                )
                .map_err(|e| format!("创建 Dock 窗口失败: {:?}", e))?,
            );
            let hwnd = hwnd_guard.get();

            DragAcceptFiles(hwnd, true);
            configure_transparent_window(hwnd, false);

            let dpi = get_window_dpi(hwnd);
            // Dock 保留 Flip-Model 双缓冲交换链以确保 60fps 悬停放大动画丝滑
            let surface = WindowSurface::new_swap_chain(gpu, hwnd, 320, 72)?;
            let empty_fmt = gpu.create_text_format(scale_f32(12.0, dpi), false, true, true, false)?;
            let tooltip = DockTooltip::create(gpu, dpi)?;

            let mut dock = Self {
                hwnd: hwnd_guard.release(),
                coord_hwnd,
                surface: Some(surface),
                empty_fmt,
                tooltip,
                pin_match_cache: HashMap::new(),
                items: Vec::new(),
                separator_after: None,
                last_items_sig: 0,
                dpi,
                mouse_in: false,
                mouse_x: -1000.0,
                mouse_y: -1000.0,
                hovered_idx: None,
                animating: false,
                last_anim_tick: None,
                drag_render_dirty: false,
                context_menu_open: false,
                fullscreen_active: false,
                middle_down_item_id: None,
                visible: true,
                is_topmost_now: false,
                taskbar_popped_now: false,
                win_x: 0,
                win_w: 320,
                win_h: 72,
                cur_y: 0.0,
                target_y: 0.0,
                y_initialized: false,
                layout: DockLayoutMetrics::default(),
                item_rects: Vec::new(),
                drag: None,
            };

            dock.sync_items(gpu, cfg, running, icons);
            dock.relayout_and_render(gpu, cfg);
            dock.show_without_raising(cfg);
            Ok(dock)
        }
    }

    fn ensure_surface(&mut self, gpu: &GpuContext, w: u32, h: u32) {
        let w = w.max(2);
        let h = h.max(2);
        if self.surface.is_none() {
            if let Ok(s) = WindowSurface::new_swap_chain(gpu, self.hwnd, w, h) {
                self.surface = Some(s);
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(gpu, w, h);
        }
    }

    pub fn toggle_visible(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        self.visible = !self.visible;
        if !self.visible {
            self.tooltip.hide();
            self.stop_anim_timer();
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            // 隐藏 Dock 时释放双缓冲交换链，静止期 0 字节显存
            self.surface = None;
        } else {
            self.y_initialized = false;
            if !self.fullscreen_active {
                self.relayout_and_render(gpu, cfg);
                self.show_without_raising(cfg);
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn set_context_menu_open(&mut self, open: bool) {
        self.context_menu_open = open;
        if open {
            self.tooltip.hide();
        }
    }

    pub fn on_context_menu_closed(&mut self, cfg: &AppConfig) {
        self.context_menu_open = false;
        self.finish_leave_if_cursor_outside();
        self.update_z_order(cfg);
    }

    /// 光标正悬停在 Dock、正在打开 Dock 菜单或正在拖拽时返回 true（非全屏下允许临时置顶）
    pub fn is_elevated_for_interaction(&self) -> bool {
        self.mouse_in || self.context_menu_open || self.drag.is_some()
    }

    /// 自动隐藏任务栏当前是否已弹出（用于非全屏下同步浮现 Dock）
    pub fn is_taskbar_popped(&self) -> bool {
        self.taskbar_popped_now
    }

    pub fn is_topmost_active(&self) -> bool {
        self.is_topmost_now
    }

    pub fn on_middle_down(&mut self, x: f32, y: f32, position_locked: bool) {
        self.middle_down_item_id = if position_locked {
            self.hit_item(x, y).map(|it| it.id)
        } else {
            None
        };
    }

    pub fn on_middle_up(&mut self, x: f32, y: f32, position_locked: bool) -> Option<DockItem> {
        let down_id = self.middle_down_item_id.take()?;
        if !position_locked {
            return None;
        }
        self.hit_item(x, y).filter(|it| it.id == down_id)
    }

    /// 供 `WM_NCHITTEST` 使用：在非拖拽态且光标位于玻璃底板上方透明空白区（且未命中当前放大的图标）时返回 true 以穿透点击
    pub fn should_hit_transparent(&self, client_x: f32, client_y: f32) -> bool {
        if self.is_dragging_active() || self.drag.is_some() {
            return false;
        }
        let m = self.layout;
        if client_y >= m.panel_top {
            return false;
        }
        if let Some(hi) = self.hovered_idx {
            if let (Some(it), Some(slot)) = (self.items.get(hi), self.item_rects.get(hi)) {
                let cx = (slot.left + slot.right) * 0.5;
                let sz = m.base_icon * it.cur_scale;
                let lift = (it.cur_scale - 1.0) * scale_f32(18.0, self.dpi);
                let top = m.center_y - sz * 0.5 - lift - scale_f32(5.0, self.dpi);
                let left = cx - sz * 0.5 - scale_f32(5.0, self.dpi);
                let right = cx + sz * 0.5 + scale_f32(5.0, self.dpi);
                if client_x >= left && client_x <= right && client_y >= top {
                    return false;
                }
            }
        }
        true
    }

    /// 接入主屏全屏游戏/视频/全屏浏览器避让：
    /// 全屏期间彻底隐藏 Dock 窗口（即使鼠标划到底部呼出自动隐藏任务栏也不浮现，避免打断 DirectFlip 造成卡顿）。
    pub fn set_fullscreen_active(&mut self, gpu: &GpuContext, active: bool, cfg: &AppConfig) {
        if self.fullscreen_active == active {
            return;
        }
        self.fullscreen_active = active;
        if active {
            self.mouse_in = false;
            self.hovered_idx = None;
            self.taskbar_popped_now = false;
            self.tooltip.hide();
            self.stop_anim_timer();
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
                if self.visible {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            self.is_topmost_now = false;
        } else if self.visible {
            self.y_initialized = false;
            self.relayout_and_render(gpu, cfg);
            self.show_without_raising(cfg);
        }
    }

    /// 锁屏/睡眠暂停会话时彻底清理定时器、Tooltip、悬停与未完成拖拽
    pub fn on_session_pause(&mut self) {
        self.stop_anim_timer();
        self.tooltip.hide();
        self.mouse_in = false;
        self.hovered_idx = None;
        self.middle_down_item_id = None;
        self.drag_render_dirty = false;
        if self.drag.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
        }
    }

    pub fn trim_hidden_overlays(&mut self) -> bool {
        self.tooltip.release_surface_if_hidden()
    }

    pub fn release_surfaces_for_gpu_reset(&mut self) {
        self.stop_anim_timer();
        self.tooltip.release_surface_now();
        if let Some(s) = self.surface.take() {
            s.release_without_commit();
        }
        for it in &mut self.items {
            it.icon = None;
        }
    }

    pub fn recreate_after_gpu_reset(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &AppConfig,
    ) {
        self.dpi = get_window_dpi(self.hwnd);
        if let Ok(fmt) = gpu.create_text_format(scale_f32(12.0, self.dpi), false, true, true, false)
        {
            self.empty_fmt = fmt;
        }
        self.tooltip.update_dpi(gpu, self.dpi);
        self.refresh_icons_from_pool(gpu, icons);
        self.y_initialized = false;
        if self.visible {
            self.relayout_and_render(gpu, cfg);
            self.update_z_order(cfg);
        }
    }

    /// 当桌面上方无外部普通应用且 Dock 处于非置顶态时，保持 Dock 位于格子与时钟之上
    pub fn ensure_above_desktop_layer(&self) {
        if !self.visible || self.is_topmost_now || self.fullscreen_active {
            return;
        }
        place_window_at_z_anchor(self.hwnd, HWND_TOP);
    }

    fn should_be_topmost(
        always_on_top: bool,
        hover_or_interacting: bool,
        taskbar_popped: bool,
        fullscreen_active: bool,
        shell_menu_foreground: bool,
    ) -> bool {
        (always_on_top || hover_or_interacting || taskbar_popped)
            && !fullscreen_active
            && !shell_menu_foreground
    }

    fn apply_z_order(&mut self, cfg: &AppConfig, also_show: bool) {
        if !self.visible || self.fullscreen_active {
            return;
        }
        // 分层置顶策略：
        // - 全屏应用（F11 / 视频 / 游戏全屏）期间 Dock 已彻底隐藏，绝不浮现；
        // - 开启 always_on_top 时：常驻 HWND_TOPMOST（仅全屏或系统开始菜单/搜索浮层打开时暂让）；
        // - 未开启 always_on_top 时：默认停在桌面层（外部应用正下方、桌面格子与时钟正上方），
        //   当非全屏且鼠标移入 Dock（悬停/菜单/拖拽）或唤出自动隐藏任务栏时临时升至最顶层，
        //   离开/任务栏收起后自动回落（开始菜单/搜索/托盘溢出浮层打开时依然让位）。
        let shell_menu = is_shell_menu_or_search_foreground();
        let hover_or_interacting = self.is_elevated_for_interaction();
        let want_top = Self::should_be_topmost(
            cfg.dock.always_on_top,
            hover_or_interacting,
            self.taskbar_popped_now,
            self.fullscreen_active,
            shell_menu,
        );
        if want_top {
            if also_show {
                show_window_at_z_anchor(self.hwnd, HWND_TOPMOST);
                self.is_topmost_now = true;
            } else if !self.is_topmost_now || !is_window_topmost(self.hwnd) {
                place_window_at_z_anchor(self.hwnd, HWND_TOPMOST);
                self.is_topmost_now = true;
            }
        } else {
            if self.is_topmost_now || is_window_topmost(self.hwnd) {
                place_window_at_z_anchor(self.hwnd, HWND_NOTOPMOST);
                self.is_topmost_now = false;
            }
            // 精准锚定到最底层外部普通应用正后方（无外部应用时置 HWND_TOP 保持在桌面格子与时钟之上）
            let anchor = lowest_visible_external_app_above_desktop_cached(std::process::id())
                .filter(|&h| !is_window_topmost(h))
                .unwrap_or(HWND_TOP);
            if also_show {
                show_window_at_z_anchor(self.hwnd, anchor);
            } else {
                place_window_at_z_anchor(self.hwnd, anchor);
            }
        }
    }

    /// 以正确的 Z-Order 锚点原子显示 Dock，绝不使用 `ShowWindow(SW_SHOWNOACTIVATE)` 误将其弹到 Z 顶
    fn show_without_raising(&mut self, cfg: &AppConfig) {
        self.apply_z_order(cfg, true);
    }

    pub fn update_z_order(&mut self, cfg: &AppConfig) {
        self.apply_z_order(cfg, false);
    }

    pub fn on_dpi_or_display_change(&mut self, gpu: &GpuContext, icons: &mut IconPool, cfg: &AppConfig) {
        self.dpi = get_window_dpi(self.hwnd);
        if let Ok(fmt) = gpu.create_text_format(scale_f32(12.0, self.dpi), false, true, true, false)
        {
            self.empty_fmt = fmt;
        }
        self.tooltip.update_dpi(gpu, self.dpi);
        self.refresh_icons_from_pool(gpu, icons);
        self.y_initialized = false;
        self.relayout_and_render(gpu, cfg);
    }

    /// 供 DPI 变化后统一从已重建的共享 IconPool 重新绑定引用
    pub fn refresh_icons_from_pool(&mut self, gpu: &GpuContext, icons: &mut IconPool) {
        for it in &mut self.items {
            if let Some(target) = it.target.as_deref() {
                if it.pinned_index.is_some() {
                    it.icon = icons.get_for_path(gpu, target);
                    continue;
                }
            }
            if let Some(first) = it.windows.first() {
                it.icon = icons.get_for_window_keyed(
                    gpu,
                    first.hwnd,
                    first.exe_path.as_deref(),
                    first.aumid.as_deref(),
                );
            }
        }
    }

    fn compute_state_signature(
        items: &[DockItem],
        sep: Option<usize>,
        cfg: &AppConfig,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sep.hash(&mut h);
        cfg.dock.bg_opacity.hash(&mut h);
        cfg.dock.icon_size.to_bits().hash(&mut h);
        cfg.dock.icon_spacing.to_bits().hash(&mut h);
        cfg.dock.bottom_gap.hash(&mut h);
        cfg.dock.hover_scale.to_bits().hash(&mut h);
        cfg.dock.show_running_apps.hash(&mut h);
        (cfg.dock.position_mode as u8).hash(&mut h);
        cfg.dock.custom_x.hash(&mut h);
        cfg.dock.custom_y.hash(&mut h);
        cfg.dock.position_locked.hash(&mut h);
        items.len().hash(&mut h);
        for it in items {
            it.id.hash(&mut h);
            it.label.hash(&mut h);
            it.windows.len().hash(&mut h);
            it.has_foreground().hash(&mut h);
            for w in &it.windows {
                (w.hwnd.0 as usize).hash(&mut h);
                w.is_minimized.hash(&mut h);
            }
        }
        h.finish()
    }

    /// 同步固定项与运行中窗口；返回 `true` 表示展示状态有实质变动（需重绘）
    pub fn sync_items(
        &mut self,
        gpu: &GpuContext,
        cfg: &AppConfig,
        running: &[RunningWindow],
        icons: &mut IconPool,
    ) -> bool {
        let prev_scales: HashMap<String, f32> = self
            .items
            .iter()
            .map(|it| (it.id.clone(), it.cur_scale))
            .collect();
        let prev_icons: HashMap<String, Option<ID2D1Bitmap1>> = self
            .items
            .iter()
            .map(|it| (it.id.clone(), it.icon.clone()))
            .collect();

        let pin_infos: Vec<PinMatchInfo> = cfg
            .dock
            .pinned
            .iter()
            .map(|pin| {
                let key = (pin.target.clone(), pin.resolved_exe.clone());
                self.pin_match_cache
                    .entry(key)
                    .or_insert_with(|| compute_pin_match_info(pin))
                    .clone()
            })
            .collect();
        if self.pin_match_cache.len() > cfg.dock.pinned.len() + 16 {
            let live_keys: HashSet<(String, Option<String>)> = cfg
                .dock
                .pinned
                .iter()
                .map(|p| (p.target.clone(), p.resolved_exe.clone()))
                .collect();
            self.pin_match_cache.retain(|k, _| live_keys.contains(k));
        }

        let (mut matched_per_pin, used_window_indices) = if cfg.dock.show_running_apps {
            match_pinned_windows(&pin_infos, running)
        } else {
            (
                vec![Vec::new(); cfg.dock.pinned.len()],
                vec![false; running.len()],
            )
        };

        let mut items = Vec::new();
        let mut seen_pin_targets: HashMap<String, usize> = HashMap::new();

        for (idx, pin) in cfg.dock.pinned.iter().enumerate() {
            let matched_entries = std::mem::take(&mut matched_per_pin[idx]);
            let mut exact_window_hwnds = HashSet::new();
            let mut matched = Vec::with_capacity(matched_entries.len());
            for entry in matched_entries {
                if entry.exact {
                    exact_window_hwnds.insert(entry.window.hwnd.0 as isize);
                }
                matched.push(entry.window);
            }
            let norm_target = normalize_path(&pin.target);
            let occ = seen_pin_targets.entry(norm_target.clone()).or_insert(0);
            let id = if *occ == 0 {
                format!("pin:{}", norm_target)
            } else {
                format!("pin:{}#{}", norm_target, *occ)
            };
            *occ += 1;
            let icon = prev_icons
                .get(&id)
                .cloned()
                .flatten()
                .or_else(|| icons.get_for_path(gpu, &pin.target));
            let cur_scale = prev_scales.get(&id).copied().unwrap_or(1.0);
            items.push(DockItem {
                id,
                label: pin.name.clone(),
                target: Some(pin.target.clone()),
                args: pin.args.clone(),
                pinned_index: Some(idx),
                windows: matched,
                exact_window_hwnds,
                icon,
                cur_scale,
                target_scale: 1.0,
            });
        }

        let pinned_count = items.len();
        let mut separator_after = None;

        if cfg.dock.show_running_apps {
            let mut groups: Vec<(String, Vec<RunningWindow>)> = Vec::new();
            for (wi, rw) in running.iter().enumerate() {
                if used_window_indices[wi] {
                    continue;
                }
                if let Some(g) = groups.iter_mut().find(|(k, _)| *k == rw.exe_key) {
                    g.1.push(rw.clone());
                } else {
                    groups.push((rw.exe_key.clone(), vec![rw.clone()]));
                }
            }

            if !groups.is_empty() && pinned_count > 0 {
                separator_after = Some(pinned_count - 1);
            }

            for (key, mut wins) in groups {
                // 组内窗口按稳定 HWND 排序，避免 3+ 窗口切来切去形成 2 窗口死循环
                wins.sort_by_key(|w| w.hwnd.0 as usize);
                let first = &wins[0];
                let id = format!("run:{}", key);
                let icon = prev_icons
                    .get(&id)
                    .cloned()
                    .flatten()
                    .or_else(|| {
                        icons.get_for_window_keyed(
                            gpu,
                            first.hwnd,
                            first.exe_path.as_deref(),
                            first.aumid.as_deref(),
                        )
                    });
                let is_uwp_app = first.aumid.is_some()
                    && first
                        .exe_key
                        .starts_with("aumid:");
                let label = if is_uwp_app {
                    first.title.clone()
                } else {
                    first
                        .exe_path
                        .as_deref()
                        .map(display_name_from_path)
                        .filter(|s| !s.eq_ignore_ascii_case("applicationframehost"))
                        .unwrap_or_else(|| first.title.clone())
                };
                // 对 UWP / MSIX WindowsApps 应用优先使用版本无关的 `shell:AppsFolder\<AUMID>` 作为启动/固定目标，
                // 彻底避免 Microsoft Store 自动更新版本号后旧 WindowsApps 目录失效导致图标消失与打不开。
                let launch_target = if let Some(ref aumid) = first.aumid {
                    let is_store_exe = first.exe_path.as_deref().is_some_and(|p| {
                        let norm = normalize_path(p);
                        norm.ends_with("applicationframehost.exe")
                            || norm.contains("\\windowsapps\\")
                    });
                    if is_uwp_app || is_store_exe {
                        Some(format!("shell:AppsFolder\\{}", aumid))
                    } else {
                        first.exe_path.clone()
                    }
                } else {
                    first.exe_path.clone()
                };
                let cur_scale = prev_scales.get(&id).copied().unwrap_or(1.0);
                let exact_window_hwnds = wins.iter().map(|w| w.hwnd.0 as isize).collect();
                items.push(DockItem {
                    id,
                    label,
                    target: launch_target,
                    args: String::new(),
                    pinned_index: None,
                    windows: wins,
                    exact_window_hwnds,
                    icon,
                    cur_scale,
                    target_scale: 1.0,
                });
            }
        }

        // 清理已消失窗口的临时图标键，防长跑后 HWND 复用脏图标
        let active_win_keys: HashSet<String> = running
            .iter()
            .filter_map(|w| w.aumid.as_deref().map(|a| format!("win:id:{}", a)))
            .collect();
        if !active_win_keys.is_empty() {
            // 仅在窗口变化时清理非存活的临时 win: 键（不移除活跃的 win:id:*）
            let mut keep = active_win_keys;
            for w in running {
                let mut pid = 0u32;
                unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                        w.hwnd,
                        Some(&mut pid),
                    );
                }
                keep.insert(format!("win:{}:{:x}", pid, w.hwnd.0 as usize));
            }
            icons.retain_active_window_keys(&keep);
        }

        let sig = Self::compute_state_signature(&items, separator_after, cfg);
        let changed = sig != self.last_items_sig || self.items.is_empty() != items.is_empty();
        self.last_items_sig = sig;
        self.items = items;
        self.separator_after = separator_after;
        self.recompute_targets(cfg);
        changed
    }

    fn is_dragging_active(&self) -> bool {
        match self.drag.as_ref() {
            Some(DockDragState::Icon { active, .. }) => *active,
            Some(DockDragState::Panel { .. }) => true,
            None => false,
        }
    }

    fn is_dragging_panel(&self) -> bool {
        matches!(self.drag, Some(DockDragState::Panel { .. }))
    }

    fn pinned_count(&self) -> usize {
        self.items
            .iter()
            .take_while(|it| it.pinned_index.is_some())
            .count()
    }

    fn effective_hover_scale(cfg: &AppConfig) -> f32 {
        // 尊重用户配置的完整 [1.0, 1.36] 范围（1.0 = 关闭放大），不再强行覆盖为 1.24
        cfg.dock.hover_scale.clamp(1.0, 1.36)
    }

    fn recompute_targets(&mut self, cfg: &AppConfig) {
        if self.is_dragging_active() || !cfg.dock.position_locked || self.context_menu_open {
            self.hovered_idx = None;
            for item in &mut self.items {
                item.target_scale = 1.0;
            }
            return;
        }
        let max_scale = Self::effective_hover_scale(cfg);
        let hit_pad = (self.layout.spacing * 0.5).max(scale_f32(5.0, self.dpi));
        let min_y = if self.hovered_idx.is_some() {
            0.0
        } else {
            (self.layout.panel_top - scale_f32(2.0, self.dpi)).max(0.0)
        };
        let (hovered, scales) = compute_single_hover_targets_2d(
            &self.item_rects,
            self.mouse_in,
            self.mouse_x,
            self.mouse_y,
            min_y,
            self.layout.win_h,
            hit_pad,
            max_scale,
        );
        self.hovered_idx = hovered;
        for (i, item) in self.items.iter_mut().enumerate() {
            item.target_scale = scales.get(i).copied().unwrap_or(1.0);
        }
    }

    pub fn on_left_down(&mut self, x: f32, y: f32, position_locked: bool) {
        if !position_locked {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                SetCapture(self.hwnd);
            }
            self.tooltip.hide();
            self.hovered_idx = None;
            for it in &mut self.items {
                it.cur_scale = 1.0;
                it.target_scale = 1.0;
            }
            self.drag = Some(DockDragState::Panel {
                start_cursor_x: pt.x,
                start_cursor_y: pt.y,
                start_win_x: self.win_x,
                start_win_y: self.cur_y.round() as i32,
                moved: false,
            });
            return;
        }
        if let Some(item) = self.hit_item(x, y) {
            if let Some(pi) = item.pinned_index {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    SetCapture(self.hwnd);
                }
                self.drag = Some(DockDragState::Icon {
                    pinned_index: pi,
                    start_screen_x: pt.x,
                    start_screen_y: pt.y,
                    cur_screen_x: pt.x,
                    cur_screen_y: pt.y,
                    active: false,
                    tear_off_ready: false,
                    order_changed: false,
                });
            }
        }
    }

    pub fn on_mouse_move(&mut self, _gpu: &GpuContext, x: f32, y: f32, cfg: &mut AppConfig) {
        if self.context_menu_open {
            return;
        }
        self.mouse_x = x;
        self.mouse_y = y;
        if !self.mouse_in {
            self.mouse_in = true;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
            }
            track_mouse_leave(self.hwnd);
            // 非全屏下光标移入 Dock 立即临时升至最顶层，离开后再延迟沉回桌面层
            self.update_z_order(cfg);
        }

        if let Some(DockDragState::Panel {
            start_cursor_x,
            start_cursor_y,
            start_win_x,
            start_win_y,
            moved,
        }) = self.drag.as_mut()
        {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            let dx = pt.x - *start_cursor_x;
            let dy = pt.y - *start_cursor_y;
            if dx.abs() >= 2 || dy.abs() >= 2 {
                *moved = true;
            }
            let (rc_mon, _, _, _) = primary_monitor_taskbar_metrics();
            let max_x = (rc_mon.right - self.win_w).max(rc_mon.left);
            let max_y = (rc_mon.bottom - self.win_h).max(rc_mon.top);
            let nx = (*start_win_x + dx).clamp(rc_mon.left, max_x);
            let ny = (*start_win_y + dy).clamp(rc_mon.top, max_y);
            self.win_x = nx;
            self.cur_y = ny as f32;
            self.target_y = ny as f32;
            self.y_initialized = true;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            return;
        }

        if matches!(self.drag, Some(DockDragState::Icon { .. })) {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            let drag_start_px = scale_f32(DRAG_START_DIP, self.dpi);
            let tear_up_px = scale_f32(TEAR_OFF_UP_DIP, self.dpi);

            let mut just_activated = false;
            let mut active_now = false;
            let mut cur_pinned_idx = 0usize;
            let mut tear_ready = false;

            if let Some(DockDragState::Icon {
                pinned_index,
                start_screen_x,
                start_screen_y,
                cur_screen_x,
                cur_screen_y,
                active,
                tear_off_ready,
                ..
            }) = self.drag.as_mut()
            {
                *cur_screen_x = pt.x;
                *cur_screen_y = pt.y;
                if !*active {
                    let dist = ((pt.x - *start_screen_x) as f32)
                        .hypot((pt.y - *start_screen_y) as f32);
                    if dist >= drag_start_px {
                        *active = true;
                        just_activated = true;
                    }
                }
                if *active {
                    active_now = true;
                    // 兼容贴顶 Custom 模式：若窗口顶边靠屏顶无法向上拉出，支持向下拖离底边取消固定
                    let panel_top_screen = self.cur_y + self.layout.panel_top;
                    let panel_bot_screen = self.cur_y + self.layout.win_h as f32;
                    let pull_dist = if panel_top_screen < tear_up_px + 24.0 {
                        pt.y as f32 - panel_bot_screen
                    } else {
                        panel_top_screen - pt.y as f32
                    };
                    tear_ready = pull_dist >= tear_up_px;
                    *tear_off_ready = tear_ready;
                    cur_pinned_idx = *pinned_index;
                }
            }

            if just_activated {
                self.tooltip.hide();
                self.hovered_idx = None;
                for it in &mut self.items {
                    it.cur_scale = 1.0;
                    it.target_scale = 1.0;
                }
            }

            if active_now {
                let pin_count = self.pinned_count().min(cfg.dock.pinned.len());
                if !tear_ready && pin_count > 1 && cur_pinned_idx < pin_count {
                    let local_x = (pt.x - self.win_x) as f32;
                    let mut target_idx = cur_pinned_idx;
                    while target_idx > 0 {
                        if let Some(r) = self.item_rects.get(target_idx - 1) {
                            let cx = (r.left + r.right) * 0.5;
                            if local_x < cx {
                                target_idx -= 1;
                                continue;
                            }
                        }
                        break;
                    }
                    while target_idx + 1 < pin_count {
                        if let Some(r) = self.item_rects.get(target_idx + 1) {
                            let cx = (r.left + r.right) * 0.5;
                            if local_x > cx {
                                target_idx += 1;
                                continue;
                            }
                        }
                        break;
                    }

                    if target_idx != cur_pinned_idx {
                        reorder_vec_item(&mut cfg.dock.pinned, cur_pinned_idx, target_idx);
                        reorder_vec_item(&mut self.items, cur_pinned_idx, target_idx);
                        for (i, it) in self.items.iter_mut().take(pin_count).enumerate() {
                            it.pinned_index = Some(i);
                        }
                        if let Some(DockDragState::Icon {
                            pinned_index,
                            order_changed,
                            ..
                        }) = self.drag.as_mut()
                        {
                            *pinned_index = target_idx;
                            *order_changed = true;
                        }
                    }
                }
                // 拖拽排序合帧节流：不在此处每次 WM_MOUSEMOVE 直接 relayout_and_render，交由 16ms 动画时钟统一重绘
                self.drag_render_dirty = true;
                self.ensure_anim_timer();
                return;
            }
        }

        if !cfg.dock.position_locked {
            return;
        }

        let prev_hovered = self.hovered_idx;
        self.recompute_targets(cfg);
        let needs_anim = prev_hovered != self.hovered_idx
            || self
                .items
                .iter()
                .any(|it| (it.target_scale - it.cur_scale).abs() > 0.004);
        if needs_anim {
            self.ensure_anim_timer();
        }
    }

    fn finish_leave_if_cursor_outside(&mut self) {
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_ok() {
                let inside = pt.x >= self.win_x
                    && pt.x <= self.win_x + self.win_w
                    && pt.y >= self.cur_y.round() as i32
                    && pt.y <= self.cur_y.round() as i32 + self.win_h;
                if !inside {
                    self.on_mouse_leave();
                }
            }
        }
    }

    fn commit_panel_custom_position(&self, cfg: &mut AppConfig) {
        cfg.dock.position_mode = DockPositionMode::Custom;
        cfg.dock.custom_x = Some(unscale_i32(self.win_x, self.dpi));
        cfg.dock.custom_y = Some(unscale_i32(self.cur_y.round() as i32, self.dpi));
    }

    fn on_left_up(
        &mut self,
        gpu: &GpuContext,
        x: f32,
        y: f32,
        cfg: &mut AppConfig,
    ) -> DockClickAction {
        if let Some(drag) = self.drag.take() {
            unsafe {
                let _ = ReleaseCapture();
            }
            match drag {
                DockDragState::Panel { moved, .. } => {
                    self.finish_leave_if_cursor_outside();
                    if moved {
                        self.commit_panel_custom_position(cfg);
                        return DockClickAction::SaveOnly;
                    }
                    return DockClickAction::None;
                }
                DockDragState::Icon {
                    pinned_index,
                    active,
                    tear_off_ready,
                    order_changed,
                    ..
                } => {
                    if active {
                        self.tooltip.hide();
                        if tear_off_ready {
                            if pinned_index < cfg.dock.pinned.len() {
                                cfg.dock.pinned.remove(pinned_index);
                                self.finish_leave_if_cursor_outside();
                                return DockClickAction::SaveAndRefresh;
                            }
                            self.relayout_and_render(gpu, cfg);
                            self.finish_leave_if_cursor_outside();
                            return DockClickAction::None;
                        }
                        self.relayout_and_render(gpu, cfg);
                        self.finish_leave_if_cursor_outside();
                        return if order_changed {
                            DockClickAction::SaveOnly
                        } else {
                            DockClickAction::None
                        };
                    }
                }
            }
        }

        if !cfg.dock.position_locked {
            return DockClickAction::None;
        }

        if let Some(it) = self.hit_item(x, y) {
            let shift_down = unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 };
            if shift_down {
                if let Some(target) = it.target {
                    return DockClickAction::Launch {
                        target,
                        args: it.args,
                    };
                }
            }
            if it.is_running() {
                let fallback_target = it.target.map(|t| (t, it.args));
                return DockClickAction::FocusWindows {
                    windows: it.windows,
                    fallback_target,
                };
            } else if let Some(target) = it.target {
                return DockClickAction::Launch {
                    target,
                    args: it.args,
                };
            }
        }
        DockClickAction::None
    }

    fn on_capture_changed(&mut self, gpu: &GpuContext, cfg: &mut AppConfig) -> bool {
        if let Some(drag) = self.drag.take() {
            match drag {
                DockDragState::Panel { moved, .. } => {
                    self.finish_leave_if_cursor_outside();
                    if moved {
                        self.commit_panel_custom_position(cfg);
                        return true;
                    }
                }
                DockDragState::Icon {
                    active,
                    order_changed,
                    ..
                } => {
                    if active {
                        self.tooltip.hide();
                        self.relayout_and_render(gpu, cfg);
                        self.finish_leave_if_cursor_outside();
                        return order_changed;
                    }
                }
            }
        }
        false
    }

    pub fn on_mouse_leave(&mut self) {
        if self.is_dragging_active() {
            return;
        }
        self.mouse_in = false;
        self.hovered_idx = None;
        self.tooltip.hide();
        self.ensure_anim_timer();
        unsafe {
            SetTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z, 220, None);
        }
    }

    pub fn on_demote_timer(&mut self, cfg: &AppConfig) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
        }
        self.update_z_order(cfg);
    }

    fn ensure_anim_timer(&mut self) {
        if !self.animating && self.visible {
            self.animating = true;
            self.last_anim_tick = Some(Instant::now());
            unsafe {
                SetTimer(self.hwnd, TIMER_DOCK_ANIM, 16, None);
            }
        }
    }

    fn stop_anim_timer(&mut self) {
        if self.animating {
            self.animating = false;
            self.last_anim_tick = None;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_DOCK_ANIM);
            }
        }
    }

    pub fn on_taskbar_event(&mut self, cfg: &AppConfig) {
        if !self.visible || self.fullscreen_active {
            return;
        }
        let (rc_mon, work_bottom, safe_bottom, popped) = primary_monitor_taskbar_metrics();
        if popped != self.taskbar_popped_now {
            self.taskbar_popped_now = popped;
            // 唤出/收起自动隐藏任务栏时同步更新 Dock 置顶态（全屏与开始菜单/搜索浮层仍避让）
            self.update_z_order(cfg);
        }
        if self.is_dragging_panel() {
            return;
        }

        let gap_px = scale_i32(cfg.dock.bottom_gap, self.dpi);
        let custom_px = cfg
            .dock
            .custom_x
            .zip(cfg.dock.custom_y)
            .map(|(cx, cy)| (scale_i32(cx, self.dpi), scale_i32(cy, self.dpi)));
        let (_, new_target_y) = compute_dock_origin(
            rc_mon,
            work_bottom,
            safe_bottom,
            self.win_w,
            self.win_h,
            gap_px,
            cfg.dock.position_mode,
            custom_px,
        );

        if !self.y_initialized {
            self.cur_y = new_target_y;
            self.target_y = new_target_y;
            self.y_initialized = true;
            return;
        }

        if cfg.dock.position_mode != DockPositionMode::FollowTaskbar {
            return;
        }

        if (new_target_y - self.target_y).abs() > 0.5 {
            self.target_y = new_target_y;
            if !cfg.dock.always_on_top
                && !self.is_elevated_for_interaction()
                && !self.taskbar_popped_now
                && lowest_visible_external_app_above_desktop_cached(std::process::id()).is_some()
            {
                // 未开启「总是置顶」且当前桌面上方有外部应用覆盖时，直接静默同步位置而不空跑 60fps 动画
                self.cur_y = new_target_y;
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND::default(),
                        self.win_x,
                        self.cur_y.round() as i32,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            } else {
                self.ensure_anim_timer();
            }
        }
    }

    pub fn step_animation(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        if !self.visible || self.fullscreen_active {
            self.stop_anim_timer();
            return;
        }
        let now = Instant::now();
        let dt = self
            .last_anim_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32().clamp(0.004, 0.05))
            .unwrap_or(0.016);
        self.last_anim_tick = Some(now);

        let scale_alpha = 1.0 - (-22.0 * dt).exp();
        let y_alpha = 1.0 - (-26.0 * dt).exp();

        let prev_hovered = self.hovered_idx;
        self.recompute_targets(cfg);

        let mut scale_moving = false;
        for it in &mut self.items {
            let diff = it.target_scale - it.cur_scale;
            if diff.abs() > 0.004 {
                it.cur_scale += diff * scale_alpha;
                scale_moving = true;
            } else if (it.cur_scale - it.target_scale).abs() > f32::EPSILON {
                it.cur_scale = it.target_scale;
                scale_moving = true;
            }
        }

        let mut y_moving = false;
        let mut y_pos_updated = false;
        // 仅 FollowTaskbar 模式在动画期间查询任务栏位置，避免 FixedBottom/Custom 60fps 无谓查询任务栏
        if !self.is_dragging_panel() && cfg.dock.position_mode == DockPositionMode::FollowTaskbar {
            let (rc_mon, work_bottom, safe_bottom, popped) = primary_monitor_taskbar_metrics();
            if popped != self.taskbar_popped_now {
                self.taskbar_popped_now = popped;
                self.update_z_order(cfg);
            }
            let gap_px = scale_i32(cfg.dock.bottom_gap, self.dpi);
            let (_, target_y) = compute_dock_origin(
                rc_mon,
                work_bottom,
                safe_bottom,
                self.win_w,
                self.win_h,
                gap_px,
                cfg.dock.position_mode,
                None,
            );
            self.target_y = target_y;

            let prev_y_px = self.cur_y.round() as i32;
            let y_diff = self.target_y - self.cur_y;
            if y_diff.abs() > 0.6 {
                self.cur_y += y_diff * y_alpha;
                y_moving = true;
                y_pos_updated = true;
            } else if (self.cur_y - self.target_y).abs() > f32::EPSILON {
                self.cur_y = self.target_y;
                // 收敛落地时若整数像素变化，必须补调 SetWindowPos 消除 ±1px 误差
                y_pos_updated = self.cur_y.round() as i32 != prev_y_px;
            }
        }

        if y_pos_updated {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    self.win_x,
                    self.cur_y.round() as i32,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }

        let drag_dirty = std::mem::take(&mut self.drag_render_dirty);
        if scale_moving || prev_hovered != self.hovered_idx || drag_dirty {
            self.render_frame(gpu, cfg);
        } else if y_pos_updated && self.tooltip.overlay.is_visible() {
            // 仅 Dock 上下滑动时同步移动 Tooltip，避免悬停提示滞留在旧 Y 位置脱节
            self.sync_tooltip_position(gpu);
        }

        if !scale_moving && !y_moving && !self.drag_render_dirty {
            self.stop_anim_timer();
        }
    }

    pub fn hit_item(&self, x: f32, y: f32) -> Option<DockItem> {
        let margin_x = (self.layout.spacing * 0.5).max(scale_f32(5.0, self.dpi));
        let top_pad = scale_f32(18.0, self.dpi);
        let bottom_pad = scale_f32(16.0, self.dpi);
        let mut best: Option<(usize, f32)> = None;
        for (i, r) in self.item_rects.iter().enumerate() {
            if x >= r.left - margin_x
                && x <= r.right + margin_x
                && y >= (r.top - top_pad).max(0.0)
                && y <= r.bottom + bottom_pad
            {
                let dist = (x - (r.left + r.right) * 0.5).abs();
                if best.map(|(_, bd)| dist < bd).unwrap_or(true) {
                    best = Some((i, dist));
                }
            }
        }
        best.and_then(|(i, _)| self.items.get(i).cloned())
    }
}

impl Drop for DockWindow {
    fn drop(&mut self) {
        self.stop_anim_timer();
        self.surface = None;
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_DOCK_DEMOTE_Z);
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn dock_origin_respects_follow_fixed_and_custom_modes() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        // 任务栏弹出时：FollowTaskbar 随 safe_bottom 上抬；FixedBottom 始终锚定预留高度后的 fixed_bottom（隐藏/弹出 Y 不变且不被遮挡）
        let (fx_hidden, fy_hidden) = compute_dock_origin(
            mon,
            1020,
            1080,
            600,
            80,
            12,
            DockPositionMode::FollowTaskbar,
            None,
        );
        let (fx_pop, fy_pop) = compute_dock_origin(
            mon,
            1020,
            1020,
            600,
            80,
            12,
            DockPositionMode::FollowTaskbar,
            None,
        );
        assert_eq!((fx_hidden, fy_hidden), (660, 988.0));
        assert_eq!((fx_pop, fy_pop), (660, 928.0));

        let (bx_hidden, by_hidden) = compute_dock_origin(
            mon,
            1020,
            1080,
            600,
            80,
            12,
            DockPositionMode::FixedBottom,
            None,
        );
        let (bx_pop, by_pop) = compute_dock_origin(
            mon,
            1020,
            1020,
            600,
            80,
            12,
            DockPositionMode::FixedBottom,
            None,
        );
        assert_eq!((bx_hidden, by_hidden), (660, 928.0));
        assert_eq!((bx_pop, by_pop), (660, 928.0));

        let (cx, cy) = compute_dock_origin(
            mon,
            1020,
            1020,
            600,
            80,
            12,
            DockPositionMode::Custom,
            Some((1700, 120)),
        );
        // X 钳位至 1920 - 600 = 1320，Y 保持 120
        assert_eq!((cx, cy), (1320, 120.0));

        // Custom 缺坐标时安全回退 FollowTaskbar
        let (rx, ry) = compute_dock_origin(
            mon,
            1020,
            1020,
            600,
            80,
            12,
            DockPositionMode::Custom,
            None,
        );
        assert_eq!((rx, ry), (660, 928.0));
    }

    #[test]
    fn dock_topmost_obeys_hover_always_on_top_and_fullscreen() {
        // 未开启「总是置顶」且未悬停、任务栏未弹出：绝不置顶
        assert!(!DockWindow::should_be_topmost(false, false, false, false, false));
        assert!(!DockWindow::should_be_topmost(false, false, false, true, false));
        assert!(!DockWindow::should_be_topmost(false, false, false, false, true));
        // 唤出自动隐藏任务栏（非全屏、非开始菜单/搜索浮层）：同步浮现 Dock；全屏或菜单浮层仍避让
        assert!(DockWindow::should_be_topmost(false, false, true, false, false));
        assert!(!DockWindow::should_be_topmost(false, false, true, true, false));
        assert!(!DockWindow::should_be_topmost(false, false, true, false, true));
        // 未开启「总是置顶」但非全屏悬停在 Dock 上：临时置顶；全屏或系统菜单浮层时必须避让
        assert!(DockWindow::should_be_topmost(false, true, false, false, false));
        assert!(!DockWindow::should_be_topmost(false, true, false, true, false));
        assert!(!DockWindow::should_be_topmost(false, true, false, false, true));
        // 开启「总是置顶」时仅在非全屏且非系统菜单浮层时置顶
        assert!(DockWindow::should_be_topmost(true, false, false, false, false));
        assert!(!DockWindow::should_be_topmost(true, false, false, true, false));
        assert!(!DockWindow::should_be_topmost(true, false, false, false, true));
    }
}
