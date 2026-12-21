use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetWindowRect, KillTimer,
    LoadCursorW, SetCursor, SetTimer, SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW,
    HWND_BOTTOM, IDC_SIZEALL, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_CAPTURECHANGED, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
    WM_WINDOWPOSCHANGING, WS_CLIPCHILDREN, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::app_msg::TIMER_CLOCK_TICK;
use crate::config::{ClockConfig, ClockFont};
use crate::d2d::{GpuContext, Rgba, WindowSurface};
use crate::guide::{snap_box_and_guides, snap_resize_and_guides, GuideLine};
use crate::ui::menu::PopupMenuBuilder;
use crate::ui::window_drag::{compute_proposed_resize_rect, hit_resize_edge, ResizeEdge};
use crate::win32::{
    configure_transparent_window, get_cursor_in_client, get_window_dpi, place_window_at_z_anchor,
    place_window_in_desktop_layer_rect, primary_monitor_and_dock_bottom, scale_f32, scale_i32,
    sink_window_to_bottom, to_wide, unscale_i32,
};
use crate::win32_raii::{
    catch_wndproc, handle_desktop_z_order_changing, handle_empty_paint, register_window_class,
    track_mouse_leave, unpack_lparam_xy, OwnedHwnd,
};

const CLOCK_CLASS_NAME: &str = "RustDeskDesktopClockClass";
const MIN_CLOCK_W_DIP: i32 = 160;
const MIN_CLOCK_H_DIP: i32 = 64;
const RESIZE_EDGE_DIP: f32 = 8.0;
const RESIZE_CORNER_DIP: f32 = 16.0;

#[derive(Clone, Copy, PartialEq)]
enum ClockDrag {
    None,
    Move {
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_win_x: i32,
        start_win_y: i32,
    },
    Resize {
        edge: ResizeEdge,
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_rect: RECT,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutFormatKey {
    win_w: u32,
    win_h: u32,
    dpi_i: i32,
    font: ClockFont,
    show_date: bool,
    show_seconds: bool,
}

fn format_local_clock(show_seconds: bool) -> (String, String, u32) {
    let st = unsafe { GetLocalTime() };
    let time_str = if show_seconds {
        format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
    } else {
        format!("{:02}:{:02}", st.wHour, st.wMinute)
    };
    let weekday = match st.wDayOfWeek {
        0 => "星期日",
        1 => "星期一",
        2 => "星期二",
        3 => "星期三",
        4 => "星期四",
        5 => "星期五",
        _ => "星期六",
    };
    let date_str = format!("{}月{}日  {}", st.wMonth, st.wDay, weekday);
    let next_ms = if show_seconds {
        (1000u32.saturating_sub(st.wMilliseconds as u32) + 18).clamp(50, 1020)
    } else {
        // 不显示秒数时精准对齐到下一分钟边界，每分钟仅唤醒 1 次（唤醒频率降低 60x）
        let rem_secs = 60u32.saturating_sub(st.wSecond as u32);
        (rem_secs * 1000)
            .saturating_sub(st.wMilliseconds as u32)
            .saturating_add(25)
            .clamp(200, 60_200)
    };
    (time_str, date_str, next_ms)
}

fn resolve_clock_time_family<'a>(gpu: &GpuContext, font: ClockFont) -> &'a str {
    let preferred = font.family_name();
    gpu.resolve_font_family(
        &[preferred, "Segoe UI Variable Display", "Segoe UI", "Microsoft YaHei UI"],
        "Microsoft YaHei UI",
    )
}

fn resolve_clock_date_family<'a>(gpu: &GpuContext, font: ClockFont) -> &'a str {
    match font {
        ClockFont::SitkaDisplay => {
            gpu.resolve_font_family(&["STZhongsong", "SimSun", "Microsoft YaHei UI"], "Microsoft YaHei UI")
        }
        ClockFont::CascadiaMono => {
            gpu.resolve_font_family(&["Cascadia Mono", "Consolas", "Microsoft YaHei UI"], "Microsoft YaHei UI")
        }
        _ => gpu.resolve_font_family(&["Segoe UI Variable Text", "Microsoft YaHei UI"], "Microsoft YaHei UI"),
    }
}

fn measure_clock_ref_widths(gpu: &GpuContext, cfg: &ClockConfig) -> (f32, f32) {
    let sample_time = if cfg.show_seconds {
        "88:88:88"
    } else {
        "88:88"
    };
    let time_family = resolve_clock_time_family(gpu, cfg.font);
    let w100_time = gpu
        .create_custom_text_format(time_family, 100.0, cfg.font.weight(), 1, true, false)
        .ok()
        .map(|ref_fmt| gpu.measure_text_width(sample_time, &ref_fmt, 4000.0).max(1.0))
        .unwrap_or_else(|| (sample_time.len() as f32) * cfg.font.width_factor() * 100.0);

    // 统一使用与实际渲染相同的日期字体测量参考宽，杜绝等宽/中宋日期被截断
    let date_family = resolve_clock_date_family(gpu, cfg.font);
    let w100_date = gpu
        .create_custom_text_format(date_family, 100.0, 400, 1, true, false)
        .ok()
        .map(|ref_fmt| {
            gpu.measure_text_width("12月28日  星期三", &ref_fmt, 4000.0)
                .max(1.0)
        })
        .unwrap_or(620.0);

    (w100_time, w100_date)
}

fn compute_clock_font_sizes(
    w100_time: f32,
    w100_date: f32,
    win_w: f32,
    win_h: f32,
    dpi: f32,
    cfg: &ClockConfig,
) -> (f32, f32) {
    let pad_x = scale_f32(14.0, dpi);
    let pad_y = scale_f32(8.0, dpi);
    let avail_w = (win_w - pad_x * 2.0).max(40.0);
    let avail_h = (win_h - pad_y * 2.0).max(24.0);

    let time_h_budget = if cfg.show_date {
        avail_h * 0.68
    } else {
        avail_h * 0.88
    };

    let fit_time_w = avail_w * (100.0 / w100_time.max(1.0)) * 0.94;
    let time_px = time_h_budget
        .min(fit_time_w)
        .clamp(scale_f32(20.0, dpi), scale_f32(260.0, dpi));

    let date_h_budget = (avail_h * 0.24).min(time_px * 0.30);
    let fit_date_w = avail_w * (100.0 / w100_date.max(1.0)) * 0.88;
    let date_px = date_h_budget
        .min(fit_date_w)
        .clamp(scale_f32(10.0, dpi), scale_f32(46.0, dpi));

    (time_px, date_px)
}

pub struct DesktopClockWindow {
    pub hwnd: HWND,
    surface: Option<WindowSurface>,
    win_w: u32,
    win_h: u32,
    dpi: f32,
    visible: bool,
    paused: bool,
    needs_redraw_on_resume: bool,
    mouse_in: bool,
    drag: ClockDrag,
    last_resize_render: Option<Instant>,
    last_time_text: String,
    last_date_text: String,
    cached_key: Option<LayoutFormatKey>,
    ref_width_cache: Option<((ClockFont, bool), (f32, f32))>,
    time_fmt: Option<IDWriteTextFormat>,
    date_fmt: Option<IDWriteTextFormat>,
}

impl DesktopClockWindow {
    pub fn register_class() {
        register_window_class(
            CLOCK_CLASS_NAME,
            Some(clock_wnd_proc),
            CS_HREDRAW | CS_VREDRAW,
            true,
        );
    }

    pub fn create(gpu: &GpuContext, cfg: &ClockConfig) -> Result<Self, String> {
        Self::register_class();
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide(CLOCK_CLASS_NAME);
            let title = to_wide("ClearDesk Clock");

            let hwnd_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN,
                    100,
                    52,
                    360,
                    132,
                    None,
                    None,
                    hinst,
                    None,
                )
                .map_err(|e| format!("创建桌面时钟窗口失败: {:?}", e))?,
            );
            let hwnd = hwnd_guard.get();

            configure_transparent_window(hwnd, true);
            let dpi = get_window_dpi(hwnd);
            let (px_x, px_y, px_w, px_h) = Self::compute_window_rect(cfg, dpi);
            place_window_in_desktop_layer_rect(hwnd, px_x, px_y, px_w, px_h);

            let surface = if cfg.enabled {
                Some(WindowSurface::new_swap_chain(
                    gpu,
                    hwnd,
                    px_w as u32,
                    px_h as u32,
                )?)
            } else {
                None
            };

            let mut clk = Self {
                hwnd: hwnd_guard.release(),
                surface,
                win_w: px_w.max(2) as u32,
                win_h: px_h.max(2) as u32,
                dpi,
                visible: cfg.enabled,
                paused: false,
                needs_redraw_on_resume: false,
                mouse_in: false,
                drag: ClockDrag::None,
                last_resize_render: None,
                last_time_text: String::new(),
                last_date_text: String::new(),
                cached_key: None,
                ref_width_cache: None,
                time_fmt: None,
                date_fmt: None,
            };

            if cfg.enabled {
                let next_ms = clk.render(gpu, cfg, true);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                clk.schedule_next_tick_ms(cfg, next_ms);
            }
            Ok(clk)
        }
    }

    fn compute_window_rect(cfg: &ClockConfig, dpi: f32) -> (i32, i32, i32, i32) {
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let min_w = scale_i32(MIN_CLOCK_W_DIP, dpi);
        let min_h = scale_i32(MIN_CLOCK_H_DIP, dpi);
        let max_w = (rc_mon.right - rc_mon.left).max(min_w);
        let max_h = (safe_bottom - rc_mon.top).max(min_h);

        let px_w = scale_i32(cfg.width.max(MIN_CLOCK_W_DIP), dpi).clamp(min_w, max_w);
        let px_h = scale_i32(cfg.height.max(MIN_CLOCK_H_DIP), dpi).clamp(min_h, max_h);

        let raw_x = match cfg.x {
            Some(dip_x) => scale_i32(dip_x, dpi),
            None => rc_mon.left + ((rc_mon.right - rc_mon.left) - px_w) / 2,
        };
        let raw_y = scale_i32(cfg.y, dpi);

        let px_x = raw_x.clamp(rc_mon.left, (rc_mon.right - px_w).max(rc_mon.left));
        let px_y = raw_y.clamp(rc_mon.top, (safe_bottom - px_h).max(rc_mon.top));
        (px_x, px_y, px_w, px_h)
    }

    fn schedule_next_tick_ms(&self, cfg: &ClockConfig, next_ms: u32) {
        unsafe {
            if !cfg.enabled || !self.visible || self.paused {
                let _ = KillTimer(self.hwnd, TIMER_CLOCK_TICK);
                return;
            }
            SetTimer(self.hwnd, TIMER_CLOCK_TICK, next_ms.max(50), None);
        }
    }

    pub fn set_paused(&mut self, gpu: &GpuContext, cfg: &ClockConfig, paused: bool) {
        if self.paused == paused {
            if !paused && self.needs_redraw_on_resume && cfg.enabled && self.visible {
                self.needs_redraw_on_resume = false;
                let next_ms = self.render(gpu, cfg, true);
                self.schedule_next_tick_ms(cfg, next_ms);
            }
            return;
        }
        self.paused = paused;
        if paused {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_CLOCK_TICK);
            }
        } else if cfg.enabled && self.visible {
            self.needs_redraw_on_resume = false;
            let next_ms = self.render(gpu, cfg, true);
            self.schedule_next_tick_ms(cfg, next_ms);
        }
    }

    /// 系统时间/时区变更（`WM_TIMECHANGE`）或唤醒恢复时强制同步时钟画面与下一次 tick
    pub fn force_refresh(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        if !self.visible || !cfg.enabled {
            return;
        }
        if self.paused {
            self.needs_redraw_on_resume = true;
            return;
        }
        let next_ms = self.render(gpu, cfg, true);
        self.schedule_next_tick_ms(cfg, next_ms);
    }

    pub fn is_dragging(&self) -> bool {
        self.drag != ClockDrag::None
    }

    pub fn release_surface_for_gpu_reset(&mut self) {
        if let Some(s) = self.surface.take() {
            s.release_without_commit();
        }
        self.cached_key = None;
        self.ref_width_cache = None;
        self.time_fmt = None;
        self.date_fmt = None;
    }

    pub fn recreate_after_gpu_reset(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        self.dpi = get_window_dpi(self.hwnd);
        if self.visible && cfg.enabled {
            self.apply_geometry_from_config(gpu, cfg);
            let next_ms = self.render(gpu, cfg, true);
            self.schedule_next_tick_ms(cfg, next_ms);
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn sync_from_config(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        self.visible = cfg.enabled;
        self.cached_key = None;
        if cfg.locked {
            self.mouse_in = false;
            self.drag = ClockDrag::None;
        }
        if cfg.enabled {
            self.apply_geometry_from_config(gpu, cfg);
            let next_ms = self.render(gpu, cfg, true);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.schedule_next_tick_ms(cfg, next_ms);
        } else {
            self.mouse_in = false;
            self.drag = ClockDrag::None;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_CLOCK_TICK);
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            // 关闭时钟时释放 DirectComposition 表面，静止期 0 字节显存
            self.surface = None;
        }
    }

    pub fn place_at_z_anchor(&mut self, insert_after: HWND) {
        if !self.visible {
            return;
        }
        place_window_at_z_anchor(self.hwnd, insert_after);
    }

    pub fn sink_to_bottom(&mut self) {
        if !self.visible {
            return;
        }
        sink_window_to_bottom(self.hwnd);
    }

    fn ensure_surface(&mut self, gpu: &GpuContext, w: u32, h: u32) {
        self.win_w = w.max(2);
        self.win_h = h.max(2);
        if self.surface.is_none() {
            if let Ok(s) = WindowSurface::new_swap_chain(gpu, self.hwnd, self.win_w, self.win_h) {
                self.surface = Some(s);
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(gpu, self.win_w, self.win_h);
        }
    }

    pub fn apply_geometry_from_config(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        let (px_x, px_y, px_w, px_h) = Self::compute_window_rect(cfg, self.dpi);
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
        if cfg.enabled {
            self.ensure_surface(gpu, self.win_w, self.win_h);
        }
    }

    pub fn on_dpi_or_display_change(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        self.dpi = get_window_dpi(self.hwnd);
        self.cached_key = None;
        self.apply_geometry_from_config(gpu, cfg);
        if self.visible {
            if !self.paused {
                let next_ms = self.render(gpu, cfg, true);
                self.schedule_next_tick_ms(cfg, next_ms);
            } else {
                // 暂停态若触发 ResizeBuffers 会清空后缓冲，标记恢复时必重绘
                self.needs_redraw_on_resume = true;
                let _ = self.render(gpu, cfg, true);
            }
        }
    }

    pub fn on_tick(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        if !self.visible || !cfg.enabled || self.paused {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_CLOCK_TICK);
            }
            return;
        }
        let next_ms = self.render(gpu, cfg, false);
        self.schedule_next_tick_ms(cfg, next_ms);
    }

    fn ensure_text_formats(&mut self, gpu: &GpuContext, cfg: &ClockConfig, win_w: f32, win_h: f32) {
        // 先核对尺寸/DPI/配置缓存键，命中则直接返回，避免无意义创建参考 TextFormat 测量字宽
        let key = LayoutFormatKey {
            win_w: self.win_w,
            win_h: self.win_h,
            dpi_i: self.dpi.round() as i32,
            font: cfg.font,
            show_date: cfg.show_date,
            show_seconds: cfg.show_seconds,
        };
        if self.cached_key == Some(key) && self.time_fmt.is_some() && self.date_fmt.is_some() {
            return;
        }
        let ref_key = (cfg.font, cfg.show_seconds);
        let (w100_time, w100_date) = match self.ref_width_cache {
            Some((k, widths)) if k == ref_key => widths,
            _ => {
                let widths = measure_clock_ref_widths(gpu, cfg);
                self.ref_width_cache = Some((ref_key, widths));
                widths
            }
        };
        let (time_px, date_px) =
            compute_clock_font_sizes(w100_time, w100_date, win_w, win_h, self.dpi, cfg);
        let time_family = resolve_clock_time_family(gpu, cfg.font);
        self.time_fmt = gpu
            .create_custom_text_format(time_family, time_px, cfg.font.weight(), 1, true, false)
            .ok();
        let date_family = resolve_clock_date_family(gpu, cfg.font);
        self.date_fmt = gpu
            .create_custom_text_format(date_family, date_px, 400, 1, true, false)
            .ok();
        self.cached_key = Some(key);
    }

    /// 渲染时钟并返回距下次更新的毫秒数（仅调用 1 次 `GetLocalTime`）
    pub fn render(&mut self, gpu: &GpuContext, cfg: &ClockConfig, force: bool) -> u32 {
        let (time_str, date_str, next_ms) = format_local_clock(cfg.show_seconds);
        let date_effective = if cfg.show_date {
            date_str.as_str()
        } else {
            ""
        };
        if !force && self.last_time_text == time_str && self.last_date_text == date_effective {
            return next_ms;
        }
        self.last_time_text = time_str.clone();
        self.last_date_text = date_effective.to_string();

        if !cfg.enabled {
            return next_ms;
        }
        self.ensure_surface(gpu, self.win_w, self.win_h);

        let win_w = self.win_w as f32;
        let win_h = self.win_h as f32;
        self.ensure_text_formats(gpu, cfg, win_w, win_h);

        let Some(surface) = self.surface.as_ref() else {
            return next_ms;
        };
        let show_chrome = !cfg.locked && (self.mouse_in || self.drag != ClockDrag::None);
        let dpi = self.dpi;
        let show_date = cfg.show_date;
        let time_fmt = self.time_fmt.as_ref();
        let date_fmt = self.date_fmt.as_ref();

        surface.draw_frame(gpu, |canvas| {
            // 平时 100% 纯透明悬浮；仅未锁定时鼠标悬停或拖动/缩放才浮现极淡微光边界与四角角标
            if show_chrome {
                let radius = scale_f32(14.0, dpi);
                let stroke = (dpi / 96.0).max(1.0);
                let inset = stroke * 0.5;
                let rect = D2D_RECT_F {
                    left: inset,
                    top: inset,
                    right: win_w - inset,
                    bottom: win_h - inset,
                };
                canvas.fill_rounded_rect(rect, radius, Rgba::new(0.08, 0.10, 0.15, 0.18));
                canvas.draw_rounded_rect(rect, radius, stroke, Rgba::white(0.28));

                let m = scale_f32(5.0, dpi);
                let arm = scale_f32(10.0, dpi).min(win_w * 0.16).min(win_h * 0.22);
                let c_stroke = scale_f32(1.5, dpi);
                let c_color = Rgba::white(0.58);
                canvas.draw_line_round(m, m, m + arm, m, c_stroke, c_color);
                canvas.draw_line_round(m, m, m, m + arm, c_stroke, c_color);
                canvas.draw_line_round(win_w - m - arm, m, win_w - m, m, c_stroke, c_color);
                canvas.draw_line_round(win_w - m, m, win_w - m, m + arm, c_stroke, c_color);
                canvas.draw_line_round(m, win_h - m, m + arm, win_h - m, c_stroke, c_color);
                canvas.draw_line_round(m, win_h - m - arm, m, win_h - m, c_stroke, c_color);
                canvas.draw_line_round(
                    win_w - m - arm,
                    win_h - m,
                    win_w - m,
                    win_h - m,
                    c_stroke,
                    c_color,
                );
                canvas.draw_line_round(
                    win_w - m,
                    win_h - m - arm,
                    win_w - m,
                    win_h - m,
                    c_stroke,
                    c_color,
                );
            }

            let pad_x = scale_f32(8.0, dpi);
            let pad_y = scale_f32(6.0, dpi);
            let avail_h = (win_h - pad_y * 2.0).max(20.0);

            if show_date {
                // 消除原先 time(0.74) 与 date(0.72) 的 2% 重叠区，保留清晰呼吸间距
                let time_rect = D2D_RECT_F {
                    left: pad_x,
                    top: pad_y,
                    right: win_w - pad_x,
                    bottom: pad_y + avail_h * 0.70,
                };
                let date_rect = D2D_RECT_F {
                    left: pad_x,
                    top: pad_y + avail_h * 0.72,
                    right: win_w - pad_x,
                    bottom: win_h - pad_y,
                };
                if let Some(fmt) = time_fmt {
                    canvas.draw_text_clock(
                        &time_str,
                        fmt,
                        time_rect,
                        dpi,
                        true,
                        Rgba::new(0.98, 0.99, 1.0, 0.98),
                    );
                }
                if let Some(fmt) = date_fmt {
                    canvas.draw_text_clock(
                        &date_str,
                        fmt,
                        date_rect,
                        dpi,
                        false,
                        Rgba::new(0.93, 0.96, 1.0, 0.90),
                    );
                }
            } else {
                let time_rect = D2D_RECT_F {
                    left: pad_x,
                    top: pad_y,
                    right: win_w - pad_x,
                    bottom: win_h - pad_y,
                };
                if let Some(fmt) = time_fmt {
                    canvas.draw_text_clock(
                        &time_str,
                        fmt,
                        time_rect,
                        dpi,
                        true,
                        Rgba::new(0.98, 0.99, 1.0, 0.98),
                    );
                }
            }
        });
        next_ms
    }

    fn hit_edge(&self, x: f32, y: f32) -> ResizeEdge {
        let edge = scale_f32(RESIZE_EDGE_DIP, self.dpi);
        let corner = scale_f32(RESIZE_CORNER_DIP, self.dpi);
        hit_resize_edge(
            x,
            y,
            self.win_w as f32,
            self.win_h as f32,
            edge,
            edge,
            edge,
            corner,
            false,
            false,
        )
    }

    fn active_cursor(&self, x: f32, y: f32, locked: bool) -> Option<PCWSTR> {
        if locked {
            return None;
        }
        Some(match self.drag {
            ClockDrag::Resize { edge, .. } if !edge.is_none() => edge.cursor_id(),
            ClockDrag::Move { .. } => IDC_SIZEALL,
            _ => {
                let edge = self.hit_edge(x, y);
                if !edge.is_none() {
                    edge.cursor_id()
                } else {
                    IDC_SIZEALL
                }
            }
        })
    }

    pub fn on_left_down(&mut self, gpu: &GpuContext, x: f32, y: f32, cfg: &ClockConfig) {
        if cfg.locked {
            return;
        }
        let mut cur = POINT::default();
        let mut rect = RECT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
            let _ = GetWindowRect(self.hwnd, &mut rect);
            SetCapture(self.hwnd);
        }
        let edge = self.hit_edge(x, y);
        if !edge.is_none() {
            self.drag = ClockDrag::Resize {
                edge,
                start_cursor_x: cur.x,
                start_cursor_y: cur.y,
                start_rect: rect,
            };
        } else {
            self.drag = ClockDrag::Move {
                start_cursor_x: cur.x,
                start_cursor_y: cur.y,
                start_win_x: rect.left,
                start_win_y: rect.top,
            };
        }
        let _ = self.render(gpu, cfg, true);
    }

    pub fn on_mouse_move(
        &mut self,
        gpu: &GpuContext,
        cfg: &ClockConfig,
        other_box_rects: &[RECT],
    ) -> Option<(Vec<GuideLine>, f32)> {
        if cfg.locked {
            if self.mouse_in || self.drag != ClockDrag::None {
                self.mouse_in = false;
                self.drag = ClockDrag::None;
                let _ = self.render(gpu, cfg, true);
            }
            return None;
        }
        if !self.mouse_in {
            self.mouse_in = true;
            track_mouse_leave(self.hwnd);
            let _ = self.render(gpu, cfg, true);
        }

        match self.drag {
            ClockDrag::Move {
                start_cursor_x,
                start_cursor_y,
                start_win_x,
                start_win_y,
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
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
                let threshold = scale_i32(10, self.dpi);
                let (mut nx, ny, mut lines) =
                    snap_box_and_guides(proposed, other_box_rects, bounds, threshold);

                let mon_cx = (rc_mon.left + rc_mon.right) / 2;
                let cur_cx = nx + w / 2;
                if (cur_cx - mon_cx).abs() <= threshold {
                    nx = (mon_cx - w / 2).clamp(bounds.left, (bounds.right - w).max(bounds.left));
                    // 屏幕居中覆盖 nx 时清除之前失效的旧垂直辅助线，避免残留幽灵蓝线
                    lines.retain(|l| (l.x0 - l.x1).abs() > (l.y0 - l.y1).abs());
                    lines.push(GuideLine {
                        x0: mon_cx as f32,
                        y0: bounds.top as f32,
                        x1: mon_cx as f32,
                        y1: (ny + h + scale_i32(28, self.dpi)).min(bounds.bottom) as f32,
                    });
                }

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
                Some((lines, self.dpi))
            }
            ClockDrag::Resize {
                edge,
                start_cursor_x,
                start_cursor_y,
                start_rect,
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let dx = cur.x - start_cursor_x;
                let dy = cur.y - start_cursor_y;

                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let bounds = RECT {
                    left: rc_mon.left,
                    top: rc_mon.top,
                    right: rc_mon.right,
                    bottom: safe_bottom,
                };
                let min_w = scale_i32(MIN_CLOCK_W_DIP, self.dpi);
                let min_h = scale_i32(MIN_CLOCK_H_DIP, self.dpi);
                let proposed = compute_proposed_resize_rect(edge, start_rect, dx, dy);

                let threshold = scale_i32(9, self.dpi);
                let (next_rc, lines) = snap_resize_and_guides(
                    proposed,
                    edge.left,
                    edge.right,
                    edge.top,
                    edge.bottom,
                    min_w,
                    min_h,
                    other_box_rects,
                    bounds,
                    threshold,
                );

                let nw = (next_rc.right - next_rc.left).max(min_w);
                let nh = (next_rc.bottom - next_rc.top).max(min_h);
                if next_rc.left != wr.left
                    || next_rc.top != wr.top
                    || nw != (wr.right - wr.left)
                    || nh != (wr.bottom - wr.top)
                {
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            next_rc.left,
                            next_rc.top,
                            nw,
                            nh,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    // 缩放渲染 16ms 合帧节流：防止高回报率游戏鼠标每像素触发 SwapChain::ResizeBuffers 掉帧
                    let allow_render = self
                        .last_resize_render
                        .map(|t| t.elapsed() >= Duration::from_millis(16))
                        .unwrap_or(true);
                    if allow_render {
                        self.last_resize_render = Some(Instant::now());
                        self.ensure_surface(gpu, nw as u32, nh as u32);
                        let _ = self.render(gpu, cfg, true);
                    }
                }
                Some((lines, self.dpi))
            }
            ClockDrag::None => None,
        }
    }

    pub fn on_left_up(&mut self, gpu: &GpuContext, cfg: &mut ClockConfig, committed: bool) -> bool {
        if self.drag == ClockDrag::None {
            return false;
        }
        let prev = self.drag;
        self.drag = ClockDrag::None;
        self.last_resize_render = None;
        unsafe {
            let _ = ReleaseCapture();
        }

        // 若被 Esc 或外部弹窗/Win+D（WM_CAPTURECHANGED）打断，立即回退至拖动前坐标，不污染配置
        if !committed {
            match prev {
                ClockDrag::Move {
                    start_win_x,
                    start_win_y,
                    ..
                } => unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_BOTTOM,
                        start_win_x,
                        start_win_y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                },
                ClockDrag::Resize { start_rect, .. } => {
                    let sw = (start_rect.right - start_rect.left).max(2);
                    let sh = (start_rect.bottom - start_rect.top).max(2);
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            start_rect.left,
                            start_rect.top,
                            sw,
                            sh,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    self.ensure_surface(gpu, sw as u32, sh as u32);
                }
                ClockDrag::None => {}
            }
            let _ = self.render(gpu, cfg, true);
            return false;
        }

        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut rect).is_err() {
                let _ = self.render(gpu, cfg, true);
                return false;
            }
        }

        // 松手后校验实时光标是否在窗口内，修复拖动离开再移回时悬停框突然消失
        let mut cur = POINT::default();
        if unsafe { GetCursorPos(&mut cur).is_ok() } {
            self.mouse_in = cur.x >= rect.left
                && cur.x <= rect.right
                && cur.y >= rect.top
                && cur.y <= rect.bottom;
            if self.mouse_in {
                track_mouse_leave(self.hwnd);
            }
        }

        let (rc_mon, _) = primary_monitor_and_dock_bottom();
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        // 确保最终尺寸与表面精确同步（补齐缩放节流跳过的最后一帧）
        self.ensure_surface(gpu, w.max(2) as u32, h.max(2) as u32);

        let mon_cx = (rc_mon.left + rc_mon.right) / 2;
        let cur_cx = rect.left + w / 2;

        if (cur_cx - mon_cx).abs() <= 2 {
            cfg.x = None;
        } else {
            cfg.x = Some(unscale_i32(rect.left, self.dpi));
        }
        cfg.y = unscale_i32(rect.top, self.dpi);
        cfg.width = unscale_i32(w, self.dpi).max(MIN_CLOCK_W_DIP);
        cfg.height = unscale_i32(h, self.dpi).max(MIN_CLOCK_H_DIP);

        let _ = self.render(gpu, cfg, true);
        true
    }

    pub fn on_mouse_leave(&mut self, gpu: &GpuContext, cfg: &ClockConfig) {
        if cfg.locked || self.drag != ClockDrag::None {
            self.mouse_in = false;
            return;
        }
        if self.mouse_in {
            self.mouse_in = false;
            let _ = self.render(gpu, cfg, true);
        }
    }
}

impl Drop for DesktopClockWindow {
    fn drop(&mut self) {
        self.surface = None;
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_CLOCK_TICK);
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

pub fn run_clock_context_menu(clock_hwnd: HWND, cur_cfg: ClockConfig) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let Some(mut menu) = PopupMenuBuilder::new() else {
        return;
    };

    const CMD_FONT_BASE: usize = 800;
    const CMD_TOGGLE_SECONDS: usize = 820;
    const CMD_TOGGLE_DATE: usize = 821;
    const CMD_TOGGLE_LOCK: usize = 822;
    const CMD_RESET_POS: usize = 823;
    const CMD_CLOSE_CLOCK: usize = 899;

    menu.submenu("字体风格", |sub| {
        for (i, f) in ClockFont::ALL.iter().enumerate() {
            sub.radio(CMD_FONT_BASE + i, f.display_label(), cur_cfg.font == *f);
        }
    })
    .checked(CMD_TOGGLE_SECONDS, "显示秒数", cur_cfg.show_seconds)
    .checked(CMD_TOGGLE_DATE, "显示日期与星期", cur_cfg.show_date)
    .separator()
    .checked(
        CMD_TOGGLE_LOCK,
        "固定位置与大小（隐藏悬停框）",
        cur_cfg.locked,
    )
    .item_enabled(CMD_RESET_POS, "重置为正上方居中", !cur_cfg.locked)
    .separator()
    .item(CMD_CLOSE_CLOCK, "关闭桌面时钟");

    let cmd = menu.track(clock_hwnd, pt, false);

    if cmd >= CMD_FONT_BASE && cmd < CMD_FONT_BASE + ClockFont::ALL.len() {
        let next_font = ClockFont::ALL[cmd - CMD_FONT_BASE];
        crate::mutate_clock(|c| {
            c.font = next_font;
        });
        return;
    }

    match cmd {
        CMD_TOGGLE_SECONDS => {
            crate::mutate_clock(|c| {
                c.show_seconds = !c.show_seconds;
            });
        }
        CMD_TOGGLE_DATE => {
            crate::mutate_clock(|c| {
                c.show_date = !c.show_date;
            });
        }
        CMD_TOGGLE_LOCK => {
            crate::mutate_clock(|c| {
                c.locked = !c.locked;
            });
        }
        CMD_RESET_POS => {
            crate::mutate_clock(|c| {
                c.x = None;
                c.y = 52;
                c.width = 360;
                c.height = 132;
            });
        }
        CMD_CLOSE_CLOCK => {
            crate::mutate_clock(|c| {
                c.enabled = false;
            });
        }
        _ => {}
    }
}

unsafe extern "system" fn clock_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_WINDOWPOSCHANGING => handle_desktop_z_order_changing(hwnd, lparam),
        WM_SETCURSOR => {
            let cur_id = crate::with_app_mut(|app| {
                let pos = get_cursor_in_client(hwnd)?;
                app.clock
                    .active_cursor(pos.x as f32, pos.y as f32, app.config.clock.locked)
            })
            .flatten();
            if let Some(id) = cur_id {
                if let Ok(cur) = LoadCursorW(None, id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_CLOCK_TICK {
                crate::with_app_mut(|app| {
                    app.sync_fullscreen_pause();
                    app.clock.on_tick(&app.gpu, &app.config.clock);
                });
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            crate::with_app_mut(|app| {
                let mut others = Vec::new();
                // 仅在真正拖动/缩放时钟且桌面格子可见时才收集对齐矩形，消除非拖动遍历与隐藏格子幽灵磁吸
                if app.clock.is_dragging() && app.boxes_visible {
                    for bx in &app.boxes {
                        if !bx.is_visible() {
                            continue;
                        }
                        let mut r = RECT::default();
                        if GetWindowRect(bx.hwnd, &mut r).is_ok() {
                            others.push(r);
                        }
                    }
                }
                if let Some((lines, dpi)) =
                    app.clock.on_mouse_move(&app.gpu, &app.config.clock, &others)
                {
                    app.guides.show_lines(&app.gpu, &lines, dpi);
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::with_app_mut(|app| app.clock.on_mouse_leave(&app.gpu, &app.config.clock));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_lparam_xy(lparam);
            crate::with_app_mut(|app| {
                app.clear_all_selections_except(None);
                app.clock.on_left_down(&app.gpu, x, y, &app.config.clock);
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            crate::with_app_mut(|app| {
                app.guides.hide();
                if app.clock.on_left_up(&app.gpu, &mut app.config.clock, true) {
                    app.mark_config_dirty();
                    app.schedule_idle_trim();
                }
            });
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            crate::with_app_mut(|app| {
                app.guides.hide();
                let _ = app.clock.on_left_up(&app.gpu, &mut app.config.clock, false);
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                crate::with_app_mut(|app| {
                    if app.clock.is_dragging() {
                        app.guides.hide();
                        let _ = app.clock.on_left_up(&app.gpu, &mut app.config.clock, false);
                    }
                });
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let cfg_snap = crate::with_app_mut(|app| {
                app.clear_all_selections_except(None);
                app.config.clock.clone()
            });
            if let Some(cfg) = cfg_snap {
                run_clock_context_menu(hwnd, cfg);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            crate::with_app_mut(|app| {
                app.clock
                    .on_dpi_or_display_change(&app.gpu, &app.config.clock);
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

    #[test]
    fn format_local_clock_formats_hm_and_hms_and_date() {
        let (hm, date, ms_hm) = format_local_clock(false);
        assert_eq!(hm.len(), 5);
        assert_eq!(&hm[2..3], ":");
        assert!(date.contains("月") && date.contains("日") && date.contains("星期"));
        assert!((200..=60_200).contains(&ms_hm));

        let (hms, _, ms_hms) = format_local_clock(true);
        assert_eq!(hms.len(), 8);
        assert_eq!(&hms[2..3], ":");
        assert_eq!(&hms[5..6], ":");
        assert!((50..=1020).contains(&ms_hms));
    }
}
