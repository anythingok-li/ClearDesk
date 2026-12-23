use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F2, VK_RETURN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetAncestor, GetClassNameW, GetCursorPos,
    GetWindowRect, SetWindowPos, ShowWindow, WindowFromPoint, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW,
    GA_ROOT, HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
    WM_CAPTURECHANGED, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_WINDOWPOSCHANGING, WS_CLIPCHILDREN,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::config::{is_recycle_bin_target, BoxMode, FreeIconConfig};
use crate::d2d::{GpuContext, Rgba, WindowSurface};
use crate::desktop_box::{handle_drop_into_box_at, rename_disk_entry_inline, BoxEntry};
use crate::guide::{snap_free_icon_and_guides, GuideLine};
use crate::icon::IconPool;
use crate::shell_ops::{
    clipboard_set_files, clipboard_set_quoted_paths, recycle_file, show_file_properties,
    show_native_shell_context_menu, show_native_shell_context_menu_many,
};
use crate::ui::menu::PopupMenuBuilder;
use crate::ui::overlay::LazyOverlayWindow;
use crate::util::{display_name_for_entry, file_type_label, normalize_path};
use crate::win32::{
    configure_transparent_window, empty_recycle_bin, get_window_dpi,
    is_point_over_desktop_wallpaper_ignoring, open_in_explorer_select, place_window_at_z_anchor,
    place_window_in_desktop_layer_rect, primary_monitor_and_dock_bottom,
    query_recycle_bin_item_count, scale_f32, scale_i32, shell_open, shell_open_as_admin,
    sink_window_to_bottom, start_system_file_drag_many_ignoring, supports_run_as_admin, to_wide,
    unscale_i32,
};
use crate::win32_raii::{
    activate_desktop_window, catch_wndproc, handle_desktop_z_order_changing, handle_empty_paint,
    register_window_class, track_mouse_leave, OwnedHwnd,
};

const FREE_ICON_CLASS: &str = "RustDeskFreeDesktopIconClass";
const DRAG_GHOST_CLASS: &str = "RustDeskDragGhostClass";
pub const FREE_ICON_W_DIP: i32 = 76;
pub const FREE_ICON_H_DIP: i32 = 86;
const DRAG_GHOST_W_DIP: i32 = 82;
const DRAG_GHOST_H_DIP: i32 = 90;

/// 跨格 / 拖到桌面空白处时的轻盈跟手图标浮层（复用 `LazyOverlayWindow` + 全局 `IconPool`）
pub struct DragGhostOverlay {
    overlay: LazyOverlayWindow,
    label_fmt: Option<IDWriteTextFormat>,
    badge_fmt: Option<IDWriteTextFormat>,
    icon_bitmap: Option<ID2D1Bitmap1>,
    last_target: String,
    last_name: String,
    last_count: usize,
    last_dpi: f32,
}

impl DragGhostOverlay {
    pub fn create() -> Result<Self, String> {
        let overlay = LazyOverlayWindow::create(DRAG_GHOST_CLASS, "DragGhost")?;
        Ok(Self {
            overlay,
            label_fmt: None,
            badge_fmt: None,
            icon_bitmap: None,
            last_target: String::new(),
            last_name: String::new(),
            last_count: 1,
            last_dpi: 0.0,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.overlay.hwnd()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_at(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        target: &str,
        name: &str,
        count: usize,
        cursor_pt: POINT,
        dpi: f32,
    ) {
        let px_w = scale_i32(DRAG_GHOST_W_DIP, dpi).max(48);
        let px_h = scale_i32(DRAG_GHOST_H_DIP, dpi).max(52);
        let (rc_mon, _) = primary_monitor_and_dock_bottom();
        let raw_x = cursor_pt.x + scale_i32(14, dpi);
        let raw_y = cursor_pt.y + scale_i32(14, dpi);
        let x = raw_x.clamp(rc_mon.left, (rc_mon.right - px_w).max(rc_mon.left));
        let y = raw_y.clamp(rc_mon.top, (rc_mon.bottom - px_h).max(rc_mon.top));
        let count = count.max(1);

        let need_redraw = !self.overlay.is_visible()
            || (self.last_dpi - dpi).abs() > 0.5
            || self.last_target != target
            || self.last_name != name
            || self.last_count != count;

        if !need_redraw {
            self.overlay.move_to(x, y);
            return;
        }

        if (self.last_dpi - dpi).abs() > 0.5 || self.label_fmt.is_none() || self.badge_fmt.is_none()
        {
            self.label_fmt = gpu
                .create_text_format(scale_f32(11.0, dpi), false, true, false, true)
                .ok();
            self.badge_fmt = gpu
                .create_text_format(scale_f32(10.5, dpi), true, true, true, false)
                .ok();
        }
        if self.last_target != target || self.icon_bitmap.is_none() {
            self.icon_bitmap = icons.get_for_path(gpu, target);
        }

        self.last_target = target.to_string();
        self.last_name = name.to_string();
        self.last_count = count;
        self.last_dpi = dpi;

        let bmp = self.icon_bitmap.as_ref();
        let fmt = self.label_fmt.as_ref();
        let badge_fmt = self.badge_fmt.as_ref();
        let label = self.last_name.as_str();
        self.overlay
            .show_and_draw(gpu, x, y, px_w as u32, px_h as u32, |canvas| {
                let w = canvas.width as f32;
                let h = canvas.height as f32;
                let inset = scale_f32(1.5, dpi);
                let stack_dx = if count > 1 { scale_f32(4.0, dpi) } else { 0.0 };
                let stack_dy = if count > 1 { scale_f32(3.0, dpi) } else { 0.0 };
                let card = D2D_RECT_F {
                    left: inset,
                    top: inset,
                    right: w - inset - stack_dx,
                    bottom: h - inset - stack_dy,
                };
                let radius = scale_f32(10.0, dpi);
                if count > 1 {
                    let back = D2D_RECT_F {
                        left: card.left + stack_dx,
                        top: card.top + stack_dy,
                        right: w - inset,
                        bottom: h - inset,
                    };
                    canvas.fill_rounded_rect(back, radius, Rgba::new(0.11, 0.14, 0.21, 0.64));
                    canvas.draw_rounded_rect(
                        back,
                        radius,
                        scale_f32(0.9, dpi),
                        Rgba::new(0.42, 0.78, 1.0, 0.36),
                    );
                }
                canvas.fill_rounded_rect(card, radius, Rgba::new(0.13, 0.17, 0.24, 0.86));
                canvas.draw_rounded_rect(
                    card,
                    radius,
                    scale_f32(1.1, dpi),
                    Rgba::new(0.42, 0.78, 1.0, 0.78),
                );

                let icon_px = scale_f32(40.0, dpi);
                let card_w = card.right - card.left;
                let icon_left = card.left + (card_w - icon_px) * 0.5;
                let icon_top = card.top + scale_f32(6.5, dpi);
                let icon_rect = D2D_RECT_F {
                    left: icon_left,
                    top: icon_top,
                    right: icon_left + icon_px,
                    bottom: icon_top + icon_px,
                };
                if let Some(b) = bmp {
                    canvas.draw_bitmap(b, icon_rect, 0.96, true);
                } else {
                    canvas.fill_rounded_rect(
                        icon_rect,
                        scale_f32(7.0, dpi),
                        Rgba::new(0.35, 0.58, 0.90, 0.85),
                    );
                }
                if let Some(f) = fmt {
                    let text_rect = D2D_RECT_F {
                        left: card.left + scale_f32(3.5, dpi),
                        top: icon_rect.bottom + scale_f32(3.5, dpi),
                        right: card.right - scale_f32(3.5, dpi),
                        bottom: card.bottom - scale_f32(2.5, dpi),
                    };
                    canvas.draw_text_shadowed(
                        label,
                        f,
                        text_rect,
                        dpi,
                        Rgba::new(0.98, 0.99, 1.0, 0.96),
                    );
                }
                if count > 1 {
                    let badge_text = if count > 99 {
                        "99+".to_string()
                    } else {
                        count.to_string()
                    };
                    let bw = scale_f32(
                        if count > 99 {
                            32.0
                        } else if count >= 10 {
                            26.0
                        } else {
                            20.0
                        },
                        dpi,
                    );
                    let bh = scale_f32(18.0, dpi);
                    let brect = D2D_RECT_F {
                        left: card.right - bw - scale_f32(2.0, dpi),
                        top: card.top + scale_f32(2.0, dpi),
                        right: card.right - scale_f32(2.0, dpi),
                        bottom: card.top + scale_f32(2.0, dpi) + bh,
                    };
                    canvas.fill_rounded_rect(brect, bh * 0.5, Rgba::new(0.24, 0.56, 0.96, 0.98));
                    canvas.draw_rounded_rect(brect, bh * 0.5, scale_f32(1.0, dpi), Rgba::white(0.85));
                    if let Some(bf) = badge_fmt {
                        canvas.draw_text(&badge_text, bf, brect, Rgba::WHITE);
                    }
                }
            });
    }

    pub fn hide(&mut self) {
        if self.overlay.is_visible() || self.icon_bitmap.is_some() {
            self.overlay.hide();
            self.icon_bitmap = None;
            self.last_target.clear();
            self.last_name.clear();
            self.last_count = 1;
        }
    }

    pub fn release_surface_if_hidden(&mut self) -> bool {
        self.overlay.release_surface_if_hidden()
    }

    pub fn release_surface_now(&mut self) {
        self.overlay.release_surface_now();
        self.label_fmt = None;
        self.badge_fmt = None;
        self.icon_bitmap = None;
        self.last_target.clear();
        self.last_name.clear();
        self.last_count = 1;
        self.last_dpi = 0.0;
    }
}

fn is_taskbar_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let root = unsafe {
        let r = GetAncestor(hwnd, GA_ROOT);
        if r.0.is_null() { hwnd } else { r }
    };
    let mut buf = [0u16; 48];
    let len = unsafe { GetClassNameW(root, &mut buf) as usize };
    if len == 0 || len > buf.len() {
        return false;
    }
    let eq = |target: &[u8]| {
        len == target.len() && buf[..len].iter().zip(target).all(|(&w, &b)| w == b as u16)
    };
    eq(b"Shell_TrayWnd") || eq(b"Shell_SecondaryTrayWnd")
}

#[derive(Clone, Copy, PartialEq)]
enum FreeIconDrag {
    None,
    Pending {
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_win_x: i32,
        start_win_y: i32,
        defer_single_select: bool,
    },
    Moving {
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_win_x: i32,
        start_win_y: i32,
        external_since: Option<Instant>,
    },
}

enum FreeIconMoveResult {
    None,
    Moving {
        lines: Vec<GuideLine>,
        dpi: f32,
        cursor: POINT,
    },
    HandOffExternalDrag,
}

enum FreeIconDropOutcome {
    None,
    NarrowToSingle,
    MovedPos {
        dip_x: i32,
        dip_y: i32,
        delta_px_x: i32,
        delta_px_y: i32,
    },
    DroppedIntoBox {
        box_hwnd: HWND,
        drop_pt: POINT,
    },
    PinnedToDock,
}

pub struct FreeDesktopIconWindow {
    pub id: String,
    pub hwnd: HWND,
    pub target: String,
    pub display_name: String,
    surface: Option<WindowSurface>,
    win_w: u32,
    win_h: u32,
    label_fmt: IDWriteTextFormat,
    icon_bitmap: Option<ID2D1Bitmap1>,
    dpi: f32,
    visible: bool,
    hovered: bool,
    selected: bool,
    drag: FreeIconDrag,
}

impl FreeDesktopIconWindow {
    pub fn register_class() {
        register_window_class(
            FREE_ICON_CLASS,
            Some(free_icon_wnd_proc),
            CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            true,
        );
    }

    pub fn create(
        gpu: &GpuContext,
        cfg: &FreeIconConfig,
        icons: &mut IconPool,
        visible: bool,
    ) -> Result<Self, String> {
        Self::register_class();
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide(FREE_ICON_CLASS);
            let name = Self::display_name_for(&cfg.target);
            let title = to_wide(&name);

            let hwnd_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN,
                    cfg.x,
                    cfg.y,
                    FREE_ICON_W_DIP,
                    FREE_ICON_H_DIP,
                    None,
                    None,
                    hinst,
                    None,
                )
                .map_err(|e| format!("创建桌面自由图标失败: {:?}", e))?,
            );
            let hwnd = hwnd_guard.get();

            configure_transparent_window(hwnd, true);
            let dpi = get_window_dpi(hwnd);
            let (px_x, px_y, px_w, px_h) = Self::compute_rect(cfg.x, cfg.y, dpi);
            place_window_in_desktop_layer_rect(hwnd, px_x, px_y, px_w, px_h);

            let surface = if visible {
                Some(WindowSurface::new_swap_chain(
                    gpu,
                    hwnd,
                    px_w as u32,
                    px_h as u32,
                )?)
            } else {
                None
            };
            let label_fmt = gpu.create_text_format(scale_f32(11.5, dpi), false, true, false, true)?;
            let icon_bitmap = if visible {
                icons.get_for_path(gpu, &cfg.target)
            } else {
                None
            };

            let win = Self {
                id: cfg.id.clone(),
                hwnd: hwnd_guard.release(),
                target: cfg.target.clone(),
                display_name: name,
                surface,
                win_w: px_w.max(2) as u32,
                win_h: px_h.max(2) as u32,
                label_fmt,
                icon_bitmap,
                dpi,
                visible,
                hovered: false,
                selected: false,
                drag: FreeIconDrag::None,
            };

            if visible {
                win.render(gpu);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            Ok(win)
        }
    }

    fn display_name_for(target: &str) -> String {
        if is_recycle_bin_target(target) {
            return "回收站".to_string();
        }
        let p = Path::new(target);
        display_name_for_entry(p, p.is_dir(), target)
    }

    pub fn is_recycle_bin(&self) -> bool {
        is_recycle_bin_target(&self.target)
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    fn compute_rect(dip_x: i32, dip_y: i32, dpi: f32) -> (i32, i32, i32, i32) {
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let px_w = scale_i32(FREE_ICON_W_DIP, dpi);
        let px_h = scale_i32(FREE_ICON_H_DIP, dpi);
        let px_x = scale_i32(dip_x, dpi).clamp(rc_mon.left, (rc_mon.right - px_w).max(rc_mon.left));
        let px_y = scale_i32(dip_y, dpi).clamp(rc_mon.top, (safe_bottom - px_h).max(rc_mon.top));
        (px_x, px_y, px_w, px_h)
    }

    fn ensure_surface(&mut self, gpu: &GpuContext) {
        if self.surface.is_none() {
            if let Ok(s) = WindowSurface::new_swap_chain(gpu, self.hwnd, self.win_w, self.win_h) {
                self.surface = Some(s);
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(gpu, self.win_w, self.win_h);
        }
    }

    pub fn set_visible(&mut self, gpu: &GpuContext, icons: &mut IconPool, visible: bool) {
        if self.set_visible_batch(gpu, icons, visible) {
            gpu.commit_dcomp();
        }
    }

    /// 批量显隐自由图标：隐藏时延后 DComp Commit，由调用方统一提交一次。
    pub fn set_visible_batch(&mut self, gpu: &GpuContext, icons: &mut IconPool, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        if visible {
            if self.icon_bitmap.is_none() {
                self.icon_bitmap = icons.get_for_path(gpu, &self.target);
            }
            self.ensure_surface(gpu);
            self.render(gpu);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            false
        } else {
            self.hovered = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if let Some(surface) = self.surface.take() {
                surface.release_without_commit();
                true
            } else {
                false
            }
        }
    }

    pub fn refresh_icon_if_needed(&mut self, gpu: &GpuContext, icons: &mut IconPool) {
        if !self.visible {
            self.icon_bitmap = None;
            return;
        }
        self.icon_bitmap = icons.get_for_path(gpu, &self.target);
        self.render(gpu);
    }

    pub fn release_surface_for_gpu_reset(&mut self) {
        self.surface = None;
        self.icon_bitmap = None;
    }

    pub fn recreate_after_gpu_reset(&mut self, gpu: &GpuContext, icons: &mut IconPool) {
        if let Ok(fmt) = gpu.create_text_format(scale_f32(11.5, self.dpi), false, true, false, true)
        {
            self.label_fmt = fmt;
        }
        if self.visible {
            self.icon_bitmap = icons.get_for_path(gpu, &self.target);
            self.ensure_surface(gpu);
            self.render(gpu);
        }
    }

    pub fn set_selected(&mut self, gpu: &GpuContext, sel: bool) {
        if self.selected != sel {
            self.selected = sel;
            if self.visible {
                self.render(gpu);
            }
        }
    }

    pub fn is_selected(&self) -> bool {
        self.selected
    }

    pub fn is_dragging(&self) -> bool {
        !matches!(self.drag, FreeIconDrag::None)
    }

    pub fn place_at_z_anchor(&mut self, insert_after: HWND) {
        place_window_at_z_anchor(self.hwnd, insert_after);
    }

    pub fn sink_to_bottom(&mut self) {
        sink_window_to_bottom(self.hwnd);
    }

    pub fn sync_from_config(
        &mut self,
        gpu: &GpuContext,
        cfg: &FreeIconConfig,
        icons: &mut IconPool,
        visible: bool,
    ) {
        let target_changed = normalize_path(&self.target) != normalize_path(&cfg.target);
        let new_name = Self::display_name_for(&cfg.target);
        let name_changed = self.display_name != new_name;
        if target_changed {
            self.target = cfg.target.clone();
            self.icon_bitmap = icons.get_for_path(gpu, &cfg.target);
        }
        if name_changed {
            self.display_name = new_name;
        }

        let (px_x, px_y, px_w, px_h) = Self::compute_rect(cfg.x, cfg.y, self.dpi);
        self.win_w = px_w.max(2) as u32;
        self.win_h = px_h.max(2) as u32;
        let mut wr = RECT::default();
        let rect_differs = unsafe {
            GetWindowRect(self.hwnd, &mut wr).is_err()
                || wr.left != px_x
                || wr.top != px_y
                || (wr.right - wr.left) != px_w
                || (wr.bottom - wr.top) != px_h
        };
        let mut size_changed = false;
        if rect_differs {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_BOTTOM,
                    px_x,
                    px_y,
                    px_w,
                    px_h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            if let Some(s) = self.surface.as_mut() {
                if s.width != self.win_w || s.height != self.win_h {
                    let _ = s.resize(gpu, self.win_w, self.win_h);
                    size_changed = true;
                }
            }
        }

        let was_visible = self.visible;
        self.set_visible(gpu, icons, visible);
        if visible && was_visible && (target_changed || name_changed || size_changed) {
            self.render(gpu);
        }
    }

    pub fn on_dpi_change(&mut self, gpu: &GpuContext, icons: &mut IconPool, cfg: &FreeIconConfig) {
        self.dpi = get_window_dpi(self.hwnd);
        if let Ok(fmt) = gpu.create_text_format(scale_f32(11.5, self.dpi), false, true, false, true)
        {
            self.label_fmt = fmt;
        }
        self.icon_bitmap = icons.get_for_path(gpu, &self.target);
        let (px_x, px_y, px_w, px_h) = Self::compute_rect(cfg.x, cfg.y, self.dpi);
        self.win_w = px_w.max(2) as u32;
        self.win_h = px_h.max(2) as u32;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_BOTTOM,
                px_x,
                px_y,
                px_w,
                px_h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        if self.visible {
            self.ensure_surface(gpu);
            self.render(gpu);
        }
    }

    pub fn to_box_entry(&self) -> BoxEntry {
        let p = Path::new(&self.target);
        let is_dir = p.is_dir();
        let norm_target = normalize_path(&self.target);
        let ext_lower = if is_dir {
            String::new()
        } else {
            p.extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase()
        };
        let file_size = if is_dir {
            0
        } else {
            std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
        };
        BoxEntry {
            name: self.display_name.clone(),
            target: self.target.clone(),
            norm_target,
            is_dir,
            type_label: file_type_label(&self.target, is_dir),
            ext_lower,
            file_size,
            modified_ns: 0,
            created_ns: 0,
        }
    }

    pub fn inline_rename_rect(&self) -> Option<RECT> {
        let mut wr = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut wr).is_err() {
                return None;
            }
        }
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let margin = scale_i32(6, self.dpi);
        let edit_w = scale_i32(146, self.dpi);
        let edit_h = scale_i32(28, self.dpi);
        let center_x = (wr.left + wr.right) / 2;
        let raw_left = center_x - edit_w / 2;
        let raw_top = wr.top + scale_i32(50, self.dpi);
        let left = raw_left.clamp(rc_mon.left + margin, (rc_mon.right - edit_w - margin).max(rc_mon.left + margin));
        let top = raw_top.clamp(rc_mon.top + margin, (safe_bottom - edit_h - margin).max(rc_mon.top + margin));
        Some(RECT {
            left,
            top,
            right: left + edit_w,
            bottom: top + edit_h,
        })
    }

    pub fn render(&self, gpu: &GpuContext) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let dpi = self.dpi;
        let selected = self.selected;
        let hovered = self.hovered || matches!(self.drag, FreeIconDrag::Moving { .. });
        let bmp = self.icon_bitmap.as_ref();
        let label_fmt = &self.label_fmt;
        let display_name = self.display_name.as_str();

        surface.draw_frame(gpu, |canvas| {
            let w = canvas.width as f32;
            let h = canvas.height as f32;
            let inset = scale_f32(1.5, dpi);
            let card_rect = D2D_RECT_F {
                left: inset,
                top: inset,
                right: w - inset,
                bottom: h - inset,
            };

            if selected {
                canvas.fill_rounded_rect(
                    card_rect,
                    scale_f32(8.0, dpi),
                    Rgba::new(0.35, 0.68, 1.0, 0.24),
                );
                canvas.draw_rounded_rect(
                    card_rect,
                    scale_f32(8.0, dpi),
                    scale_f32(0.9, dpi),
                    Rgba::new(0.45, 0.76, 1.0, 0.62),
                );
            } else if hovered {
                canvas.fill_rounded_rect(card_rect, scale_f32(8.0, dpi), Rgba::white(0.14));
                canvas.draw_rounded_rect(
                    card_rect,
                    scale_f32(8.0, dpi),
                    scale_f32(0.8, dpi),
                    Rgba::white(0.24),
                );
            }

            let icon_px = scale_f32(42.0, dpi);
            let icon_left = (w - icon_px) * 0.5;
            let icon_top = scale_f32(6.0, dpi);
            let icon_rect = D2D_RECT_F {
                left: icon_left,
                top: icon_top,
                right: icon_left + icon_px,
                bottom: icon_top + icon_px,
            };

            if let Some(b) = bmp {
                // 静态自由图标仅在状态变化时重绘，使用 HIGH_QUALITY_CUBIC 保证图标边缘锐利清晰
                canvas.draw_bitmap(b, icon_rect, 1.0, true);
            } else {
                canvas.fill_rounded_rect(
                    icon_rect,
                    scale_f32(8.0, dpi),
                    Rgba::new(0.35, 0.55, 0.85, 0.85),
                );
            }

            let text_rect = D2D_RECT_F {
                left: scale_f32(3.0, dpi),
                top: icon_rect.bottom + scale_f32(4.0, dpi),
                right: w - scale_f32(3.0, dpi),
                bottom: h - scale_f32(2.0, dpi),
            };
            canvas.draw_text_ambient_shadow(
                display_name,
                label_fmt,
                text_rect,
                dpi,
                Rgba::new(0.97, 0.98, 1.0, 0.98),
            );
        });
    }

    fn on_left_down(&mut self, gpu: &GpuContext, ctrl_held: bool, preserve_multi_on_click: bool) {
        let mut cur = POINT::default();
        let mut wr = RECT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
            let _ = GetWindowRect(self.hwnd, &mut wr);
        }
        let defer_single_select = !ctrl_held && preserve_multi_on_click;
        if ctrl_held {
            self.selected = !self.selected;
        } else {
            self.selected = true;
        }
        self.drag = FreeIconDrag::Pending {
            start_cursor_x: cur.x,
            start_cursor_y: cur.y,
            start_win_x: wr.left,
            start_win_y: wr.top,
            defer_single_select,
        };
        self.render(gpu);
    }

    fn on_mouse_move(
        &mut self,
        gpu: &GpuContext,
        box_rects: &[RECT],
        other_icon_rects: &[RECT],
        own_drop_rects: &[RECT],
        wallpaper_ignore: &[HWND],
    ) -> FreeIconMoveResult {
        if !self.hovered {
            self.hovered = true;
            track_mouse_leave(self.hwnd);
            self.render(gpu);
        }

        match self.drag {
            FreeIconDrag::Pending {
                start_cursor_x,
                start_cursor_y,
                start_win_x,
                start_win_y,
                ..
            } => {
                let mut cur = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                }
                let threshold = scale_f32(10.0, self.dpi);
                if ((cur.x - start_cursor_x) as f32).hypot((cur.y - start_cursor_y) as f32)
                    >= threshold
                {
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                    self.drag = FreeIconDrag::Moving {
                        start_cursor_x,
                        start_cursor_y,
                        start_win_x,
                        start_win_y,
                        external_since: None,
                    };
                    self.render(gpu);
                }
                FreeIconMoveResult::None
            }
            FreeIconDrag::Moving {
                start_cursor_x,
                start_cursor_y,
                start_win_x,
                start_win_y,
                mut external_since,
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }

                let over_own = own_drop_rects.iter().any(|r| {
                    cur.x >= r.left && cur.x <= r.right && cur.y >= r.top && cur.y <= r.bottom
                });
                let over_self = cur.x >= wr.left
                    && cur.x <= wr.right
                    && cur.y >= wr.top
                    && cur.y <= wr.bottom;
                let over_external = !over_own
                    && !over_self
                    && !is_point_over_desktop_wallpaper_ignoring(cur, wallpaper_ignore);
                if over_external {
                    let under = unsafe { WindowFromPoint(cur) };
                    if under != self.hwnd && !under.0.is_null() && !is_taskbar_window(under) {
                        let now = Instant::now();
                        let since = *external_since.get_or_insert(now);
                        if now.saturating_duration_since(since).as_millis() >= 150 {
                            self.drag = FreeIconDrag::None;
                            unsafe {
                                let _ = ReleaseCapture();
                                let _ = SetWindowPos(
                                    self.hwnd,
                                    HWND_BOTTOM,
                                    start_win_x,
                                    start_win_y,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                                );
                            }
                            self.render(gpu);
                            return FreeIconMoveResult::HandOffExternalDrag;
                        }
                    } else {
                        external_since = None;
                    }
                } else {
                    external_since = None;
                }
                self.drag = FreeIconDrag::Moving {
                    start_cursor_x,
                    start_cursor_y,
                    start_win_x,
                    start_win_y,
                    external_since,
                };

                let w = wr.right - wr.left;
                let h = wr.bottom - wr.top;
                let raw_x = start_win_x + (cur.x - start_cursor_x);
                let raw_y = start_win_y + (cur.y - start_cursor_y);

                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let bounds = RECT {
                    left: rc_mon.left,
                    top: rc_mon.top,
                    right: rc_mon.right,
                    bottom: safe_bottom,
                };
                let proposed = RECT {
                    left: raw_x,
                    top: raw_y,
                    right: raw_x + w,
                    bottom: raw_y + h,
                };
                let threshold = scale_i32(8, self.dpi);
                let (nx, ny, lines) = snap_free_icon_and_guides(
                    proposed,
                    box_rects,
                    other_icon_rects,
                    bounds,
                    threshold,
                );

                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_BOTTOM,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                FreeIconMoveResult::Moving {
                    lines,
                    dpi: self.dpi,
                    cursor: cur,
                }
            }
            FreeIconDrag::None => FreeIconMoveResult::None,
        }
    }

    fn on_left_up(
        &mut self,
        gpu: &GpuContext,
        committed: bool,
        box_targets: &[(HWND, RECT)],
        dock_rect: Option<RECT>,
    ) -> FreeIconDropOutcome {
        let prev = self.drag;
        self.drag = FreeIconDrag::None;
        if let FreeIconDrag::Pending {
            defer_single_select: true,
            ..
        } = prev
        {
            return if committed {
                FreeIconDropOutcome::NarrowToSingle
            } else {
                FreeIconDropOutcome::None
            };
        }
        let FreeIconDrag::Moving {
            start_win_x,
            start_win_y,
            ..
        } = prev
        else {
            return FreeIconDropOutcome::None;
        };

        unsafe {
            let _ = ReleaseCapture();
        }

        if !committed {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_BOTTOM,
                    start_win_x,
                    start_win_y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            self.render(gpu);
            return FreeIconDropOutcome::None;
        }

        let mut cur = POINT::default();
        let mut wr = RECT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
            let _ = GetWindowRect(self.hwnd, &mut wr);
        }

        for &(box_hwnd, br) in box_targets {
            if cur.x >= br.left && cur.x <= br.right && cur.y >= br.top && cur.y <= br.bottom {
                // 先复位原坐标：若目标格子接收并移除自由图标，窗口将被销毁；若拒收则不会滞留在格子底下
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_BOTTOM,
                        start_win_x,
                        start_win_y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                self.render(gpu);
                return FreeIconDropOutcome::DroppedIntoBox {
                    box_hwnd,
                    drop_pt: cur,
                };
            }
        }

        if !self.is_recycle_bin() {
            if let Some(dr) = dock_rect {
                if cur.x >= dr.left && cur.x <= dr.right && cur.y >= dr.top && cur.y <= dr.bottom {
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            start_win_x,
                            start_win_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    self.render(gpu);
                    return FreeIconDropOutcome::PinnedToDock;
                }
            }
        }

        let dip_x = unscale_i32(wr.left, self.dpi);
        let dip_y = unscale_i32(wr.top, self.dpi);
        let delta_px_x = wr.left - start_win_x;
        let delta_px_y = wr.top - start_win_y;
        self.render(gpu);
        FreeIconDropOutcome::MovedPos {
            dip_x,
            dip_y,
            delta_px_x,
            delta_px_y,
        }
    }

    fn on_mouse_leave(&mut self, gpu: &GpuContext) {
        if matches!(self.drag, FreeIconDrag::Moving { .. }) {
            return;
        }
        if self.hovered {
            self.hovered = false;
            self.render(gpu);
        }
    }
}

impl Drop for FreeDesktopIconWindow {
    fn drop(&mut self) {
        self.surface = None;
        unsafe {
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

struct FreeIconMenuSnapshot {
    icon_id: String,
    entry: BoxEntry,
    is_pinned: bool,
    target_boxes: Vec<(HWND, String)>,
    batch_items: Vec<(Option<String>, String)>,
    selected_free_icon_ids: Vec<String>,
}

fn run_free_icon_context_menu(hwnd: HWND, snap: FreeIconMenuSnapshot) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let Some(mut menu) = PopupMenuBuilder::new() else {
        return;
    };

    if is_recycle_bin_target(&snap.entry.target) {
        const CMD_RB_OPEN: usize = 920;
        const CMD_RB_EMPTY: usize = 921;
        const CMD_RB_HIDE: usize = 922;

        let item_count = query_recycle_bin_item_count();
        let empty_label = if item_count > 0 {
            format!("清空回收站（{} 项）…", item_count)
        } else {
            "清空回收站".to_string()
        };
        menu.default_item(CMD_RB_OPEN, "打开回收站")
            .item_enabled(CMD_RB_EMPTY, &empty_label, item_count > 0)
            .separator()
            .item(CMD_RB_HIDE, "隐藏回收站图标");

        match menu.track(hwnd, pt, false) {
            CMD_RB_OPEN => shell_open(&snap.entry.target, ""),
            CMD_RB_EMPTY => {
                let _ = empty_recycle_bin(hwnd);
                crate::with_app_mut(|app| app.refresh_recycle_bin_icon());
            }
            CMD_RB_HIDE => {
                crate::with_app_mut(|app| app.set_recycle_bin_visible(false));
            }
            _ => {}
        }
        return;
    }

    const CMD_OPEN: usize = 900;
    const CMD_RUNAS: usize = 901;
    const CMD_CUT: usize = 902;
    const CMD_COPY: usize = 903;
    const CMD_RENAME: usize = 904;
    const CMD_LOC: usize = 905;
    const CMD_RETURN_INBOX: usize = 906;
    const CMD_PIN_DOCK: usize = 907;
    const CMD_PROPS: usize = 908;
    const CMD_NATIVE: usize = 909;
    const CMD_DELETE: usize = 910;
    const CMD_COPY_PATH: usize = 911;
    const CMD_MOVE_BOX_BASE: usize = 950;

    let multi_count = snap.batch_items.len();
    let is_multi = multi_count > 1;
    let batch_paths: Vec<String> = snap.batch_items.iter().map(|(_, p)| p.clone()).collect();

    if is_multi {
        let shortcut_ids = crate::shortcut_box_ids_snapshot();
        let delete_plan = crate::build_delete_plan(&snap.batch_items, &shortcut_ids);
        let delete_label = crate::format_delete_menu_label(&delete_plan);
        menu.default_item(CMD_OPEN, &format!("打开（{} 项）", multi_count))
            .separator()
            .item(CMD_CUT, &format!("剪切（{} 项）\tCtrl+X", multi_count))
            .item(CMD_COPY, &format!("复制（{} 项）\tCtrl+C", multi_count))
            .item(
                CMD_COPY_PATH,
                &format!("复制文件路径（{} 项）\tCtrl+Shift+C", multi_count),
            )
            .item(CMD_DELETE, &delete_label)
            .separator();
        if !snap.target_boxes.is_empty() {
            menu.submenu("归入格子", |sub| {
                for (i, (_, title)) in snap.target_boxes.iter().enumerate() {
                    sub.item(CMD_MOVE_BOX_BASE + i, title);
                }
            });
        }
        if !snap.selected_free_icon_ids.is_empty() {
            menu.item(
                CMD_RETURN_INBOX,
                &format!(
                    "批量收回桌面未分类 / 移出展示（{} 个自由图标）",
                    snap.selected_free_icon_ids.len()
                ),
            );
        }
        menu.item(CMD_PIN_DOCK, &format!("固定到 Dock（{} 项）", multi_count))
            .item(CMD_NATIVE, "更多 Windows 原生选项…");
    } else {
        let can_runas = supports_run_as_admin(&snap.entry.target);
        let is_desktop_file = crate::organizer::is_in_desktop_dirs(Path::new(&snap.entry.target));
        let ret_label = if is_desktop_file {
            "收回桌面未分类格（不删文件）"
        } else {
            "移出桌面展示（保留原目录文件）"
        };

        menu.default_item(CMD_OPEN, "打开");
        if can_runas {
            menu.item(CMD_RUNAS, "以管理员身份运行");
        }
        menu.separator()
            .item(CMD_CUT, "剪切\tCtrl+X")
            .item(CMD_COPY, "复制\tCtrl+C")
            .item(CMD_COPY_PATH, "复制文件路径\tCtrl+Shift+C")
            .item(CMD_DELETE, "删除（移到回收站）\tDelete")
            .separator()
            .item(CMD_RENAME, "重命名\tF2")
            .item(CMD_LOC, "在资源管理器中定位");

        if !snap.target_boxes.is_empty() {
            menu.submenu("归入格子", |sub| {
                for (i, (_, title)) in snap.target_boxes.iter().enumerate() {
                    sub.item(CMD_MOVE_BOX_BASE + i, title);
                }
            });
        }

        menu.item(CMD_RETURN_INBOX, ret_label);
        if !snap.is_pinned {
            menu.item(CMD_PIN_DOCK, "固定到 Dock");
        }
        menu.item(CMD_PROPS, "属性")
            .item(CMD_NATIVE, "更多 Windows 原生选项…");
    }

    let cmd = menu.track(hwnd, pt, false);

    if cmd >= CMD_MOVE_BOX_BASE && cmd < CMD_MOVE_BOX_BASE + snap.target_boxes.len() {
        let box_hwnd = snap.target_boxes[cmd - CMD_MOVE_BOX_BASE].0;
        let source_pairs: Vec<(String, String)> = snap
            .batch_items
            .iter()
            .filter_map(|(sid, p)| sid.clone().map(|id| (id, normalize_path(p))))
            .collect();
        handle_drop_into_box_at(box_hwnd, batch_paths, None, None, source_pairs);
        return;
    }

    match cmd {
        CMD_OPEN => {
            if is_multi {
                crate::execute_open_items(hwnd, &batch_paths);
            } else {
                shell_open(&snap.entry.target, "");
            }
        }
        CMD_RUNAS => shell_open_as_admin(hwnd, &snap.entry.target, ""),
        CMD_CUT => {
            let _ = clipboard_set_files(hwnd, &batch_paths, true);
        }
        CMD_COPY => {
            let _ = clipboard_set_files(hwnd, &batch_paths, false);
        }
        CMD_COPY_PATH => {
            let _ = clipboard_set_quoted_paths(hwnd, &batch_paths);
        }
        CMD_RENAME => {
            let rect = crate::with_app_mut(|app| {
                app.free_icons
                    .iter()
                    .find(|f| f.hwnd == hwnd)
                    .and_then(|f| f.inline_rename_rect())
            })
            .flatten();
            rename_disk_entry_inline(hwnd, &snap.entry, rect, true);
        }
        CMD_LOC => open_in_explorer_select(&snap.entry.target),
        CMD_RETURN_INBOX => {
            if is_multi && !snap.selected_free_icon_ids.is_empty() {
                let ids: HashSet<String> = snap.selected_free_icon_ids.into_iter().collect();
                crate::with_app_mut(|app| {
                    let before = app.config.free_icons.len();
                    app.config.free_icons.retain(|f| !ids.contains(&f.id));
                    if app.config.free_icons.len() != before {
                        let _ = app.save_config_now();
                        app.refresh_all_boxes();
                    }
                });
            } else {
                crate::return_free_icon_to_inbox(&snap.icon_id);
            }
        }
        CMD_PIN_DOCK => {
            if is_multi {
                crate::with_app_mut(|app| app.pin_files_to_dock(&batch_paths));
            } else {
                crate::with_app_mut(|app| app.pin_file_to_dock(snap.entry.target));
            }
        }
        CMD_PROPS => show_file_properties(hwnd, &snap.entry.target),
        CMD_NATIVE => {
            if is_multi {
                show_native_shell_context_menu_many(hwnd, &batch_paths, pt);
            } else {
                show_native_shell_context_menu(hwnd, &snap.entry.target, pt);
            }
            crate::with_app_mut(|app| app.refresh_all_boxes());
        }
        CMD_DELETE => {
            if is_multi {
                let shortcut_ids = crate::shortcut_box_ids_snapshot();
                crate::execute_delete_selected_items(hwnd, snap.batch_items, &shortcut_ids);
            } else if recycle_file(hwnd, &snap.entry.target) {
                crate::with_app_mut(|app| app.refresh_all_boxes_after_delete());
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn free_icon_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_WINDOWPOSCHANGING => handle_desktop_z_order_changing(hwnd, lparam),
        WM_MOUSEMOVE => {
            let ext_drag = crate::with_app_mut(|app| {
                let idx = app.free_icons.iter().position(|f| f.hwnd == hwnd)?;
                let dragging = app.free_icons[idx].is_dragging();
                let mut box_rects = Vec::new();
                let mut other_icon_rects = Vec::new();
                let mut own_drop = Vec::new();
                let wallpaper_ignore = if dragging {
                    if app.boxes_visible {
                        for bx in &app.boxes {
                            let mut r = RECT::default();
                            if GetWindowRect(bx.hwnd, &mut r).is_ok() {
                                box_rects.push(r);
                                own_drop.push(r);
                            }
                        }
                    }
                    for (i, fi) in app.free_icons.iter().enumerate() {
                        if i != idx && fi.visible {
                            let mut r = RECT::default();
                            if GetWindowRect(fi.hwnd, &mut r).is_ok() {
                                other_icon_rects.push(r);
                                own_drop.push(r);
                            }
                        }
                    }
                    if app.dock.is_visible() {
                        let mut dr = RECT::default();
                        if GetWindowRect(app.dock.hwnd, &mut dr).is_ok() {
                            own_drop.push(dr);
                        }
                    }
                    app.wallpaper_ignore_hwnds(&[hwnd])
                } else {
                    Vec::new()
                };

                match app.free_icons[idx].on_mouse_move(
                    &app.gpu,
                    &box_rects,
                    &other_icon_rects,
                    &own_drop,
                    &wallpaper_ignore,
                ) {
                    FreeIconMoveResult::Moving { lines, dpi, cursor } => {
                        let hovered_box = app.update_box_drop_indicator_at(cursor, None);
                        let over_dock = hovered_box.is_none()
                            && app.dock.is_visible()
                            && {
                                let mut dr = RECT::default();
                                GetWindowRect(app.dock.hwnd, &mut dr).is_ok()
                                    && cursor.x >= dr.left
                                    && cursor.x <= dr.right
                                    && cursor.y >= dr.top
                                    && cursor.y <= dr.bottom
                            };
                        let selected_count = app.collect_all_selected_paths().len().max(1);
                        if hovered_box.is_some() || over_dock || selected_count > 1 {
                            app.guides.hide();
                            let target = app.free_icons[idx].target.clone();
                            let name = app.free_icons[idx].display_name.clone();
                            app.drag_ghost.show_at(
                                &app.gpu,
                                &mut app.icons,
                                &target,
                                &name,
                                selected_count,
                                cursor,
                                dpi,
                            );
                        } else {
                            app.drag_ghost.hide();
                            app.guides.show_lines(&app.gpu, &lines, dpi);
                        }
                        None
                    }
                    FreeIconMoveResult::HandOffExternalDrag => {
                        app.guides.hide();
                        app.drag_ghost.hide();
                        app.clear_all_box_drop_indicators();
                        let mut paths = app.collect_all_selected_paths();
                        if paths.is_empty() {
                            paths.push(app.free_icons[idx].target.clone());
                        }
                        let ignore = app.wallpaper_ignore_hwnds(&[hwnd]);
                        app.clear_all_selections_except(None);
                        Some((paths, ignore))
                    }
                    FreeIconMoveResult::None => None,
                }
            })
            .flatten();

            if let Some((paths, ignore)) = ext_drag {
                let _ = start_system_file_drag_many_ignoring(&paths, &ignore);
                crate::with_app_mut(|app| {
                    app.refresh_all_boxes_after_delete();
                });
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::with_app_mut(|app| {
                if let Some(fi) = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd) {
                    fi.on_mouse_leave(&app.gpu);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            // 激活必须在 with_app_mut 借用之外执行，避免重入 WM_ACTIVATE 导致 borrow_mut 冲突
            activate_desktop_window(hwnd);
            crate::with_app_mut(|app| {
                let already_sel = app
                    .free_icons
                    .iter()
                    .find(|f| f.hwnd == hwnd)
                    .is_some_and(|f| f.is_selected());
                let total_sel = if already_sel && !ctrl {
                    app.collect_all_selected_items().len()
                } else {
                    0
                };
                let preserve_multi = !ctrl && already_sel && total_sel > 1;
                if !ctrl && !preserve_multi {
                    app.clear_all_selections_except(Some(hwnd));
                }
                if let Some(fi) = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd) {
                    fi.on_left_down(&app.gpu, ctrl, preserve_multi);
                    let is_sel = fi.is_selected();
                    if is_sel {
                        app.note_selection_activity_mode(hwnd, ctrl || preserve_multi);
                    } else {
                        app.remove_selection_owner(hwnd);
                    }
                } else {
                    app.sync_selection_watch();
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            let committed = msg == WM_LBUTTONUP;
            enum PostUpAction {
                DroppedIntoBox {
                    box_hwnd: HWND,
                    paths: Vec<String>,
                    source_pairs: Vec<(String, String)>,
                    drop_pt: POINT,
                },
                PinnedToDock(Vec<String>),
            }
            let outcome = crate::with_app_mut(|app| {
                app.guides.hide();
                app.drag_ghost.hide();
                app.clear_all_box_drop_indicators();
                let idx = app.free_icons.iter().position(|f| f.hwnd == hwnd)?;
                let mut box_targets = Vec::new();
                if app.boxes_visible {
                    for bx in &app.boxes {
                        let mut r = RECT::default();
                        if GetWindowRect(bx.hwnd, &mut r).is_ok() {
                            box_targets.push((bx.hwnd, r));
                        }
                    }
                }
                let dock_rect = if app.dock.is_visible() {
                    let mut dr = RECT::default();
                    GetWindowRect(app.dock.hwnd, &mut dr).ok().map(|_| dr)
                } else {
                    None
                };
                let res =
                    app.free_icons[idx].on_left_up(&app.gpu, committed, &box_targets, dock_rect);
                match res {
                    FreeIconDropOutcome::NarrowToSingle => {
                        app.clear_all_selections_except(Some(hwnd));
                        if let Some(fi) = app.free_icons.get_mut(idx) {
                            fi.set_selected(&app.gpu, true);
                        }
                        app.note_selection_activity_mode(hwnd, false);
                        None
                    }
                    FreeIconDropOutcome::MovedPos {
                        dip_x,
                        dip_y,
                        delta_px_x,
                        delta_px_y,
                    } => {
                        let id = app.free_icons[idx].id.clone();
                        let mut any_moved = false;
                        if let Some(fc) = app.config.free_icons.iter_mut().find(|c| c.id == id) {
                            if fc.x != dip_x || fc.y != dip_y {
                                fc.x = dip_x;
                                fc.y = dip_y;
                                any_moved = true;
                            }
                        }
                        if delta_px_x != 0 || delta_px_y != 0 {
                            let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                            for (i, fi) in app.free_icons.iter_mut().enumerate() {
                                if i == idx || !fi.is_selected() || !fi.visible {
                                    continue;
                                }
                                let mut wr = RECT::default();
                                if GetWindowRect(fi.hwnd, &mut wr).is_ok() {
                                    let w = wr.right - wr.left;
                                    let h = wr.bottom - wr.top;
                                    let nx = (wr.left + delta_px_x)
                                        .clamp(rc_mon.left, (rc_mon.right - w).max(rc_mon.left));
                                    let ny = (wr.top + delta_px_y)
                                        .clamp(rc_mon.top, (safe_bottom - h).max(rc_mon.top));
                                    let _ = SetWindowPos(
                                        fi.hwnd,
                                        HWND_BOTTOM,
                                        nx,
                                        ny,
                                        0,
                                        0,
                                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                                    );
                                    let fid = fi.id.clone();
                                    let fdip_x = unscale_i32(nx, fi.dpi);
                                    let fdip_y = unscale_i32(ny, fi.dpi);
                                    if let Some(fc) =
                                        app.config.free_icons.iter_mut().find(|c| c.id == fid)
                                    {
                                        fc.x = fdip_x;
                                        fc.y = fdip_y;
                                        any_moved = true;
                                    }
                                }
                            }
                        }
                        if any_moved {
                            app.mark_config_dirty();
                            app.schedule_idle_trim();
                        }
                        app.note_selection_activity_mode(hwnd, true);
                        None
                    }
                    FreeIconDropOutcome::DroppedIntoBox { box_hwnd, drop_pt } => {
                        let mut all_items = if app.free_icons[idx].is_recycle_bin() {
                            vec![(None, app.free_icons[idx].to_box_entry())]
                        } else {
                            app.collect_all_selected_items()
                        };
                        if all_items.is_empty() {
                            all_items.push((None, app.free_icons[idx].to_box_entry()));
                        }
                        let mut seen = HashSet::new();
                        let mut paths = Vec::with_capacity(all_items.len());
                        let mut source_pairs = Vec::new();
                        for (sid, e) in all_items {
                            if seen.insert(e.norm_target.clone()) {
                                paths.push(e.target);
                            }
                            if let Some(id) = sid {
                                source_pairs.push((id, e.norm_target));
                            }
                        }
                        app.clear_all_selections_except(None);
                        Some(PostUpAction::DroppedIntoBox {
                            box_hwnd,
                            paths,
                            source_pairs,
                            drop_pt,
                        })
                    }
                    FreeIconDropOutcome::PinnedToDock => {
                        let mut paths = app.collect_all_selected_paths();
                        if paths.is_empty() {
                            paths.push(app.free_icons[idx].target.clone());
                        }
                        app.clear_all_selections_except(None);
                        Some(PostUpAction::PinnedToDock(paths))
                    }
                    FreeIconDropOutcome::None => {
                        if app.free_icons[idx].is_selected() {
                            app.note_selection_activity_mode(hwnd, true);
                        } else {
                            app.remove_selection_owner(hwnd);
                        }
                        None
                    }
                }
            })
            .flatten();

            if let Some(act) = outcome {
                match act {
                    PostUpAction::DroppedIntoBox {
                        box_hwnd,
                        paths,
                        source_pairs,
                        drop_pt,
                    } => {
                        handle_drop_into_box_at(
                            box_hwnd,
                            paths,
                            Some(drop_pt),
                            None,
                            source_pairs,
                        );
                    }
                    PostUpAction::PinnedToDock(paths) => {
                        crate::with_app_mut(|app| app.pin_files_to_dock(&paths));
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let target = crate::with_app_mut(|app| {
                let fi = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd)?;
                fi.drag = FreeIconDrag::None;
                fi.set_selected(&app.gpu, false);
                let t = fi.target.clone();
                app.sync_selection_watch();
                Some(t)
            })
            .flatten();
            if let Some(t) = target {
                shell_open(&t, "");
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                crate::with_app_mut(|app| {
                    app.guides.hide();
                    app.drag_ghost.hide();
                    app.clear_all_box_drop_indicators();
                    if let Some(fi) = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd) {
                        if fi.is_dragging() {
                            let _ = fi.on_left_up(&app.gpu, false, &[], None);
                        } else {
                            fi.set_selected(&app.gpu, false);
                        }
                    }
                    app.sync_selection_watch();
                });
                return LRESULT(0);
            }
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let key_ctx = crate::with_app_mut(|app| {
                let (is_rb, entry) = app
                    .free_icons
                    .iter()
                    .find(|f| f.hwnd == hwnd)
                    .map(|f| (f.is_recycle_bin(), f.to_box_entry()))?;
                if is_rb {
                    return Some((true, entry, Vec::new(), Vec::new()));
                }
                let mut all_items: Vec<(Option<String>, String)> = app
                    .collect_all_selected_items()
                    .into_iter()
                    .map(|(sid, e)| (sid, e.target))
                    .collect();
                if all_items.is_empty() {
                    all_items.push((None, entry.target.clone()));
                }
                let all_paths: Vec<String> = all_items.iter().map(|(_, p)| p.clone()).collect();
                Some((false, entry, all_items, all_paths))
            })
            .flatten();
            if let Some((is_rb, ent, all_items, all_paths)) = key_ctx {
                if is_rb {
                    if !ctrl && !shift && vk == VK_RETURN.0 {
                        shell_open(&ent.target, "");
                    }
                    return LRESULT(0);
                }
                match (ctrl, shift, vk) {
                    (true, true, 0x43) => {
                        let _ = clipboard_set_quoted_paths(hwnd, &all_paths);
                        crate::with_app_mut(|app| app.touch_selection_activity());
                    }
                    (true, false, 0x43) => {
                        let _ = clipboard_set_files(hwnd, &all_paths, false);
                        crate::with_app_mut(|app| app.touch_selection_activity());
                    }
                    (true, false, 0x58) => {
                        let _ = clipboard_set_files(hwnd, &all_paths, true);
                        crate::with_app_mut(|app| app.touch_selection_activity());
                    }
                    (false, false, v) if v == VK_F2.0 && all_items.len() == 1 => {
                        let rect = crate::with_app_mut(|app| {
                            app.pause_selection_watch();
                            app.free_icons
                                .iter()
                                .find(|f| f.hwnd == hwnd)
                                .and_then(|f| f.inline_rename_rect())
                        })
                        .flatten();
                        rename_disk_entry_inline(hwnd, &ent, rect, true);
                        crate::with_app_mut(|app| app.resume_selection_watch(true));
                    }
                    (false, _, v) if v == VK_DELETE.0 => {
                        let shortcut_ids = crate::shortcut_box_ids_snapshot();
                        crate::execute_delete_selected_items(hwnd, all_items, &shortcut_ids);
                    }
                    (false, false, v) if v == VK_RETURN.0 => {
                        crate::with_app_mut(|app| app.clear_all_selections_except(None));
                        crate::execute_open_items(hwnd, &all_paths);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let snap = crate::with_app_mut(|app| {
                let already_sel = app
                    .free_icons
                    .iter()
                    .find(|f| f.hwnd == hwnd)
                    .is_some_and(|f| f.is_selected());
                if !ctrl && !already_sel {
                    app.clear_all_selections_except(Some(hwnd));
                }
                let (fi_id, fi_target, fi_entry, fi_is_rb) = {
                    let fi = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd)?;
                    fi.set_selected(&app.gpu, true);
                    (
                        fi.id.clone(),
                        fi.target.clone(),
                        fi.to_box_entry(),
                        fi.is_recycle_bin(),
                    )
                };
                if fi_is_rb {
                    app.clear_all_selections_except(Some(hwnd));
                    let out = FreeIconMenuSnapshot {
                        icon_id: fi_id,
                        entry: fi_entry,
                        is_pinned: false,
                        target_boxes: Vec::new(),
                        batch_items: Vec::new(),
                        selected_free_icon_ids: Vec::new(),
                    };
                    app.note_selection_activity_mode(hwnd, false);
                    app.pause_selection_watch();
                    return Some(out);
                }
                let norm = normalize_path(&fi_target);
                let is_pinned = app
                    .config
                    .dock
                    .pinned
                    .iter()
                    .any(|p| normalize_path(&p.target) == norm);
                let target_boxes = app
                    .boxes
                    .iter()
                    .filter_map(|bx| {
                        let bc = app.config.boxes.iter().find(|c| c.id == bx.id)?;
                        match bc.mode {
                            BoxMode::DesktopGroup | BoxMode::Shortcuts | BoxMode::DesktopInbox => {
                                Some((bx.hwnd, bc.title.clone()))
                            }
                            BoxMode::Folder => {
                                Some((bx.hwnd, format!("{}（移动文件）", bc.title)))
                            }
                        }
                    })
                    .collect();
                let batch_items: Vec<(Option<String>, String)> = app
                    .collect_all_selected_items()
                    .into_iter()
                    .map(|(sid, e)| (sid, e.target))
                    .collect();
                let selected_free_icon_ids: Vec<String> = app
                    .free_icons
                    .iter()
                    .filter(|f| f.is_selected())
                    .map(|f| f.id.clone())
                    .collect();
                let out = FreeIconMenuSnapshot {
                    icon_id: fi_id,
                    entry: fi_entry,
                    is_pinned,
                    target_boxes,
                    batch_items,
                    selected_free_icon_ids,
                };
                app.note_selection_activity_mode(hwnd, ctrl || already_sel);
                app.pause_selection_watch();
                Some(out)
            })
            .flatten();
            if let Some(s) = snap {
                run_free_icon_context_menu(hwnd, s);
                crate::with_app_mut(|app| app.resume_selection_watch(true));
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as f32;
            crate::with_app_mut(|app| {
                let effective_dpi = if new_dpi >= 48.0 {
                    new_dpi
                } else {
                    get_window_dpi(hwnd)
                };
                app.icons.update_dpi(effective_dpi);
                if let Some(fi) = app.free_icons.iter_mut().find(|f| f.hwnd == hwnd) {
                    if let Some(cfg) = app.config.free_icons.iter().find(|c| c.id == fi.id) {
                        fi.on_dpi_change(&app.gpu, &mut app.icons, cfg);
                    }
                }
            });
            LRESULT(0)
        }
        WM_PAINT => handle_empty_paint(hwnd),
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    #[test]
    fn free_icon_sync_from_config_restores_position_and_visibility() {
        let gpu = GpuContext::new().expect("GpuContext 初始化失败");
        let mut icons = IconPool::new(96.0);
        let target = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let moved_cfg = FreeIconConfig {
            id: "free-test-restore".to_string(),
            target: target.clone(),
            x: 400,
            y: 260,
        };
        let mut win = FreeDesktopIconWindow::create(&gpu, &moved_cfg, &mut icons, false)
            .expect("创建自由图标窗口失败");
        assert!(unsafe { !IsWindowVisible(win.hwnd).as_bool() });

        let restored_cfg = FreeIconConfig {
            id: "free-test-restore".to_string(),
            target,
            x: 80,
            y: 100,
        };
        win.sync_from_config(&gpu, &restored_cfg, &mut icons, true);

        let (expected_x, expected_y, expected_w, expected_h) =
            FreeDesktopIconWindow::compute_rect(80, 100, win.dpi);
        let mut wr = RECT::default();
        unsafe {
            GetWindowRect(win.hwnd, &mut wr).expect("GetWindowRect 失败");
        }
        assert_eq!((wr.left, wr.top), (expected_x, expected_y));
        assert_eq!(
            (wr.right - wr.left, wr.bottom - wr.top),
            (expected_w, expected_h)
        );
        assert!(unsafe { IsWindowVisible(win.hwnd).as_bool() });

        win.sync_from_config(&gpu, &restored_cfg, &mut icons, false);
        assert!(unsafe { !IsWindowVisible(win.hwnd).as_bool() });
    }
}
