use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, SetWindowPos, ShowWindow, HTTRANSPARENT,
    HWND_TOPMOST, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_NCHITTEST, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::d2d::{FrameCanvas, GpuContext, WindowSurface};
use crate::win32::to_wide;
use crate::win32_raii::{catch_wndproc, register_window_class};

unsafe extern "system" fn click_through_overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || {
        if msg == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    })
}

/// 统一点击穿透、按需创建/销毁共享 DC 交换链表面的轻量浮层基座
/// （对齐辅助线、拖拽预览幻影、Dock Tooltip、格子标题栏 Tooltip 共用，静止期 0 显存）
pub struct LazyOverlayWindow {
    hwnd: HWND,
    surface: Option<WindowSurface>,
    visible: bool,
    origin_x: i32,
    origin_y: i32,
}

impl LazyOverlayWindow {
    pub fn create(class_name: &str, title: &str) -> Result<Self, String> {
        register_window_class(
            class_name,
            Some(click_through_overlay_proc),
            Default::default(),
            false,
        );
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide(class_name);
            let title_w = to_wide(title);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOREDIRECTIONBITMAP,
                PCWSTR(cls.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                0,
                0,
                2,
                2,
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("创建浮层窗口({})失败: {:?}", title, e))?;

            Ok(Self {
                hwnd,
                surface: None,
                visible: false,
                origin_x: 0,
                origin_y: 0,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn geometry(&self) -> Option<(i32, i32, u32, u32)> {
        self.surface
            .as_ref()
            .map(|s| (self.origin_x, self.origin_y, s.width, s.height))
    }

    /// 仅移动浮层位置（零 D2D 重绘开销，用于 Dock 动画期跟随 Tooltip）
    pub fn move_to(&mut self, x: i32, y: i32) {
        if self.origin_x == x && self.origin_y == y {
            return;
        }
        self.origin_x = x;
        self.origin_y = y;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn show_and_draw(
        &mut self,
        gpu: &GpuContext,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        draw_fn: impl FnOnce(&FrameCanvas<'_>),
    ) {
        let w = w.max(2);
        let h = h.max(2);
        self.origin_x = x;
        self.origin_y = y;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                w as i32,
                h as i32,
                SWP_NOACTIVATE,
            );
        }
        if self.surface.is_none() {
            if let Ok(s) = WindowSurface::new_swap_chain(gpu, self.hwnd, w, h) {
                self.surface = Some(s);
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(gpu, w, h);
        }
        if let Some(surface) = self.surface.as_ref() {
            surface.draw_frame(gpu, draw_fn);
        }
        if !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }

    /// 轻量隐藏浮层：保留 SwapChain 以便高频划入/磁吸秒速复用，由空闲修剪（`release_surface_if_hidden`）回收显存
    pub fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// 空闲修剪阶段调用：仅在浮层已隐藏时归还显存（静止期 0 显存）
    pub fn release_surface_if_hidden(&mut self) -> bool {
        if !self.visible {
            if let Some(s) = self.surface.take() {
                s.release_without_commit();
                return true;
            }
        }
        false
    }

    /// 强制释放表面（GPU 设备丢失重建或退出时调用）
    pub fn release_surface_now(&mut self) {
        self.visible = false;
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        if let Some(s) = self.surface.take() {
            s.release_without_commit();
        }
    }
}

impl Drop for LazyOverlayWindow {
    fn drop(&mut self) {
        self.surface = None;
        unsafe {
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
