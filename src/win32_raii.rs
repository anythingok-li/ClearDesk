use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, DeleteDC, DeleteObject, EndPaint, HDC, HGDIOBJ, PAINTSTRUCT};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::CloseClipboard;
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Registry::{RegCloseKey, HKEY};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyMenu, DestroyWindow, GetSystemMetrics, LoadCursorW, LoadImageW,
    RegisterClassExW, SetForegroundWindow, HICON, HMENU, IDC_ARROW, IMAGE_ICON, LR_SHARED,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SWP_NOACTIVATE, SWP_NOZORDER, WINDOWPOS,
    WNDCLASSEXW, WNDCLASS_STYLES, WNDPROC,
};

use crate::win32::{is_window_raising, lowest_visible_external_app_above_desktop_cached, to_wide};

// ============================================================================
// 零开销 Win32 / COM / GDI RAII 资源守卫（杜绝任何早退路径句柄泄漏）
// ============================================================================

pub struct OwnedHandle(pub HANDLE);

impl OwnedHandle {
    pub fn get(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() && !self.0.is_invalid() {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub struct OwnedHwnd(pub HWND);

impl OwnedHwnd {
    pub fn get(&self) -> HWND {
        self.0
    }

    pub fn release(mut self) -> HWND {
        let h = self.0;
        self.0 = HWND::default();
        h
    }
}

impl Drop for OwnedHwnd {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

pub struct OwnedHMenu(pub HMENU);

impl OwnedHMenu {
    pub fn get(&self) -> HMENU {
        self.0
    }

    pub fn release(mut self) -> HMENU {
        let h = self.0;
        self.0 = HMENU::default();
        h
    }
}

impl Drop for OwnedHMenu {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

pub struct OwnedGdiObj(pub HGDIOBJ);

impl OwnedGdiObj {
    pub fn raw(&self) -> *mut c_void {
        self.0.0
    }
}

impl Drop for OwnedGdiObj {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

pub struct OwnedHdc(pub HDC);

impl OwnedHdc {
    pub fn get(&self) -> HDC {
        self.0
    }
}

impl Drop for OwnedHdc {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

pub struct OwnedRegKey(pub HKEY);

impl OwnedRegKey {
    pub fn get(&self) -> HKEY {
        self.0
    }
}

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        unsafe {
            if !self.0.0.is_null() {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

pub struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

pub struct OleGuard {
    inited: bool,
}

impl OleGuard {
    pub fn init() -> Self {
        let inited = unsafe { OleInitialize(None).is_ok() };
        Self { inited }
    }
}

impl Drop for OleGuard {
    fn drop(&mut self) {
        if self.inited {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

pub struct ComStaGuard {
    inited: bool,
}

impl ComStaGuard {
    pub fn init() -> Self {
        let inited = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        Self { inited }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.inited {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub struct CoTaskMemPtr<T>(pub *mut T);

impl<T> Drop for CoTaskMemPtr<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const c_void));
            }
        }
    }
}

// ============================================================================
// 共享 Win32 窗口样板与 FFI Panic 边界防护
// ============================================================================

#[inline]
pub fn catch_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    f: impl FnOnce() -> LRESULT,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        let detail = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic");
        let text = to_wide(&format!(
            "[ClearDesk] wndproc panic (msg=0x{:x}): {}\n",
            msg, detail
        ));
        unsafe {
            OutputDebugStringW(PCWSTR(text.as_ptr()));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    })
}

#[inline]
pub fn catch_ffi<R>(fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// 将 Win32 整数资源 ID（`MAKEINTRESOURCEW`）安全封装为 `PCWSTR`，避免裸指针强转
#[inline]
pub fn make_int_resource(id: u16) -> PCWSTR {
    PCWSTR(std::ptr::without_provenance::<u16>(id as usize))
}

thread_local! {
    static REGISTERED_CLASSES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub fn register_window_class(
    class_name: &str,
    wnd_proc: WNDPROC,
    style: WNDCLASS_STYLES,
    with_arrow_cursor: bool,
) {
    let already = REGISTERED_CLASSES.with(|set| set.borrow().contains(class_name));
    if already {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(class_name);
        let hcursor = if with_arrow_cursor {
            LoadCursorW(None, IDC_ARROW).unwrap_or_default()
        } else {
            Default::default()
        };
        let hicon = LoadImageW(
            hinst,
            make_int_resource(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON).max(32),
            GetSystemMetrics(SM_CYICON).max(32),
            LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        let hicon_sm = LoadImageW(
            hinst,
            make_int_resource(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON).max(16),
            GetSystemMetrics(SM_CYSMICON).max(16),
            LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style,
            lpfnWndProc: wnd_proc,
            hInstance: hinst.into(),
            hIcon: hicon,
            hIconSm: hicon_sm,
            hCursor: hcursor,
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom != 0 {
            REGISTERED_CLASSES.with(|set| {
                set.borrow_mut().insert(class_name.to_string());
            });
        }
    }
}

#[inline]
pub fn unpack_lparam_xy(lparam: LPARAM) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

pub fn track_mouse_leave(hwnd: HWND) {
    unsafe {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        let _ = TrackMouseEvent(&mut tme);
    }
}

thread_local! {
    static ALLOW_ACTIVATE_HWND: Cell<isize> = const { Cell::new(0) };
}

struct AllowActivateGuard(isize);
impl Drop for AllowActivateGuard {
    fn drop(&mut self) {
        ALLOW_ACTIVATE_HWND.with(|c| c.set(self.0));
    }
}

/// 在保持桌面组件压底（不遮挡正常窗口）的前提下赋予键盘焦点，
/// 解决 WS_EX_NOACTIVATE + SWP_NOACTIVATE 导致 SetFocus 静默失败、Ctrl+X/C/V/A/Delete 无效的问题。
pub fn activate_desktop_window(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let prev = ALLOW_ACTIVATE_HWND.with(|c| {
        let old = c.get();
        c.set(hwnd.0 as isize);
        old
    });
    let _guard = AllowActivateGuard(prev);
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
    }
}

/// 桌面层组件（格子/时钟/自由图标）通用层级守护：
/// 永不遮挡外部普通应用窗口，同时绝不再盲目强塞 `HWND_BOTTOM` 导致窗口沉到壁纸（Progman/WorkerW）背面。
pub unsafe fn handle_desktop_z_order_changing(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    if !is_window_raising(hwnd) && lparam.0 != 0 {
        let wp = &mut *(lparam.0 as *mut WINDOWPOS);
        if ALLOW_ACTIVATE_HWND.with(|c| c.get()) != hwnd.0 as isize {
            wp.flags |= SWP_NOACTIVATE;
        }
        if (wp.flags & SWP_NOZORDER).0 == 0 {
            if let Some(anchor) = lowest_visible_external_app_above_desktop_cached(std::process::id()) {
                wp.hwndInsertAfter = anchor;
            } else {
                wp.flags |= SWP_NOZORDER;
            }
        }
    }
    LRESULT(0)
}

/// DirectComposition 窗口通用空 WM_PAINT 应答
pub unsafe fn handle_empty_paint(hwnd: HWND) -> LRESULT {
    let mut ps = PAINTSTRUCT::default();
    let _ = BeginPaint(hwnd, &mut ps);
    let _ = EndPaint(hwnd, &ps);
    LRESULT(0)
}
