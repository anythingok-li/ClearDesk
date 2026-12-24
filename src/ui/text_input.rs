use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWCP_ROUNDSMALL,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreatePen, CreateSolidBrush, GetStockObject, PtInRect, RoundRect, SelectObject,
    SetBkColor, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PS_SOLID,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::EM_SETSEL;
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, GetFocus, GetKeyState, SetActiveWindow, SetFocus, VK_CONTROL,
    VK_ESCAPE, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetAncestor,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect,
    GetWindowThreadProcessId, IsDialogMessageW, IsWindow, KillTimer, PostQuitMessage, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WindowFromPoint,
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, ES_AUTOHSCROLL, ES_CENTER, GA_ROOT, HMENU, HWND_TOPMOST, IDOK,
    MSG, SWP_NOMOVE, SWP_NOSIZE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_PAINT, WM_SETFOCUS, WM_SETFONT, WM_TIMER, WS_CAPTION, WS_CHILD,
    WS_EX_DLGMODALFRAME, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};

use crate::app_msg::TIMER_INLINE_EDIT_WATCH;

use crate::win32::{
    get_window_class, get_window_dpi, get_window_title, is_desktop_foreground,
    primary_monitor_and_dock_bottom, scale_i32, to_wide, AttachThreadInputGuard,
};
use crate::win32_raii::{catch_wndproc, register_window_class, OwnedGdiObj, OwnedHwnd};

/// 检测目标编辑控件是否正处于中文/日韩输入法（IME）组字态
unsafe fn is_ime_composing(hwnd: HWND) -> bool {
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return false;
    }
    let bytes = ImmGetCompositionStringW(himc, GCS_COMPSTR, None, 0);
    let _ = ImmReleaseContext(hwnd, himc);
    bytes > 0
}

/// 判断即将获得焦点的窗口是否属于 IME 候选框、Win+. 表情面板、Win+V 剪贴板等系统输入辅助浮窗
fn is_input_helper_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let cls = get_window_class(hwnd);
    matches!(
        cls.as_str(),
        "IME"
            | "MSCTFIME UI"
            | "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow_WASDK"
            | "XamlExplorerHostIslandWindow"
            | "ApplicationFrameWindow"
            | "CiceroUIWndFrame"
            | "CandidateWindow"
            | "SoPY_Comp"
            | "SoPY_Status"
    ) || cls.contains("IME")
        || cls.contains("Candidate")
}

const INPUT_DLG_CLASS: &str = "RustDeskInputDialogClass";
const INLINE_EDIT_CLASS: &str = "RustDeskInlineTitleEditClass";
const IDC_EDIT_INPUT: usize = 1001;
const IDC_BTN_OK: usize = 1002;
const IDC_BTN_CANCEL: usize = 1003;

// 深蓝灰 Fluent 暗色配色（BGR COLORREF）
const DARK_DLG_BG: COLORREF = COLORREF(0x002E211A); // #1A212E
const DARK_EDIT_BG: COLORREF = COLORREF(0x003E2E25); // #252E3E
const DARK_TEXT_FG: COLORREF = COLORREF(0x00FFF8F5); // #F5F8FF
const ACCENT_BORDER: COLORREF = COLORREF(0x00FFAE62); // #62AEFF

fn apply_dark_theme_to_ctrl(hwnd: HWND, sub_app: &str) {
    use std::sync::OnceLock;
    type SetWindowThemeFn = unsafe extern "system" fn(HWND, PCWSTR, PCWSTR) -> i32;
    static FN_CACHE: OnceLock<Option<SetWindowThemeFn>> = OnceLock::new();

    let func = *FN_CACHE.get_or_init(|| unsafe {
        let dll = to_wide("uxtheme.dll");
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return None;
        };
        GetProcAddress(hmod, windows::core::PCSTR(c"SetWindowTheme".as_ptr().cast()))
            .map(|f| std::mem::transmute::<_, SetWindowThemeFn>(f))
    });
    if let Some(set_theme) = func {
        let app = to_wide(sub_app);
        unsafe {
            let _ = set_theme(hwnd, PCWSTR(app.as_ptr()), PCWSTR::null());
        }
    }
}

fn create_ui_font(height_px: i32, bold: bool) -> OwnedGdiObj {
    let font_name = to_wide("Microsoft YaHei UI");
    let hfont: HFONT = unsafe {
        CreateFontW(
            -height_px.max(10),
            0,
            0,
            0,
            if bold {
                FW_SEMIBOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(font_name.as_ptr()),
        )
    };
    OwnedGdiObj(hfont.into())
}

// ============================================================================
// 1. 深色 Win11 现代文本输入弹窗（修复黑顶白身割裂、重入崩溃、WM_QUIT 吞没与泄漏）
// ============================================================================

struct InputDialogState {
    edit_hwnd: HWND,
    dlg_bg_brush: HBRUSH,
    edit_bg_brush: HBRUSH,
    allow_empty: bool,
    result: Option<String>,
    done: bool,
}

fn dialog_submit_result(raw: &str, allow_empty: bool) -> Option<String> {
    let trimmed = raw.trim();
    if allow_empty || !trimmed.is_empty() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

thread_local! {
    static INPUT_STATE: RefCell<Option<InputDialogState>> = const { RefCell::new(None) };
}

pub fn prompt_text_dialog(
    owner: HWND,
    title: &str,
    prompt: &str,
    default_value: &str,
) -> Option<String> {
    prompt_text_dialog_inner(owner, title, prompt, default_value, false)
}

pub fn prompt_text_dialog_allow_empty(
    owner: HWND,
    title: &str,
    prompt: &str,
    default_value: &str,
) -> Option<String> {
    prompt_text_dialog_inner(owner, title, prompt, default_value, true)
}

fn prompt_text_dialog_inner(
    owner: HWND,
    title: &str,
    prompt: &str,
    default_value: &str,
    allow_empty: bool,
) -> Option<String> {
    // 防止模态弹窗嵌套重入破坏线程局部状态
    if INPUT_STATE.with(|s| s.borrow().is_some()) {
        return None;
    }

    unsafe {
        register_window_class(INPUT_DLG_CLASS, Some(input_dlg_proc), Default::default(), true);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(INPUT_DLG_CLASS);
        let dpi = if !owner.0.is_null() {
            get_window_dpi(owner)
        } else {
            96.0
        };
        let client_w = scale_i32(360, dpi);
        let client_h = scale_i32(130, dpi);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex_style: WINDOW_EX_STYLE = WS_EX_DLGMODALFRAME | WS_EX_TOPMOST;
        let mut outer = RECT {
            left: 0,
            top: 0,
            right: client_w,
            bottom: client_h,
        };
        let _ = AdjustWindowRectExForDpi(&mut outer, style, false, ex_style, dpi.round() as u32);
        let w = (outer.right - outer.left).max(client_w);
        let h = (outer.bottom - outer.top).max(client_h);
        let (rc_mon, _) = primary_monitor_and_dock_bottom();
        let x = rc_mon.left + ((rc_mon.right - rc_mon.left) - w) / 2;
        let y = rc_mon.top + ((rc_mon.bottom - rc_mon.top) - h) / 2;

        let title_w = to_wide(title);
        let dlg_guard = OwnedHwnd(
            CreateWindowExW(
                ex_style,
                PCWSTR(cls.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                style,
                x,
                y,
                w,
                h,
                owner,
                None,
                hinst,
                None,
            )
            .ok()?,
        );
        let dlg = dlg_guard.get();

        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            dlg,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            std::mem::size_of_val(&corner) as u32,
        );
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(
            dlg,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const c_void,
            std::mem::size_of_val(&dark) as u32,
        );

        let font_guard = create_ui_font(scale_i32(14, dpi), false);
        let dlg_brush_guard = OwnedGdiObj(CreateSolidBrush(DARK_DLG_BG).into());
        let edit_brush_guard = OwnedGdiObj(CreateSolidBrush(DARK_EDIT_BG).into());

        let mut crc = RECT::default();
        let (cw, ch) = if GetClientRect(dlg, &mut crc).is_ok() && crc.right > 0 && crc.bottom > 0 {
            (crc.right - crc.left, crc.bottom - crc.top)
        } else {
            (client_w, client_h)
        };
        let pad = scale_i32(16, dpi);

        let static_cls = to_wide("STATIC");
        let prompt_w = to_wide(prompt);
        let lbl = CreateWindowExW(
            Default::default(),
            PCWSTR(static_cls.as_ptr()),
            PCWSTR(prompt_w.as_ptr()),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_i32(14, dpi),
            (cw - pad * 2).max(scale_i32(80, dpi)),
            scale_i32(22, dpi),
            dlg,
            None,
            hinst,
            None,
        )
        .ok()?;

        let edit_cls = to_wide("EDIT");
        let def_w = to_wide(default_value);
        let edit = CreateWindowExW(
            Default::default(),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR(def_w.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WINDOW_STYLE(ES_AUTOHSCROLL as u32)
                | windows::Win32::UI::WindowsAndMessaging::WS_BORDER,
            pad,
            scale_i32(42, dpi),
            (cw - pad * 2).max(scale_i32(80, dpi)),
            scale_i32(28, dpi),
            dlg,
            HMENU(IDC_EDIT_INPUT as *mut c_void),
            hinst,
            None,
        )
        .ok()?;
        apply_dark_theme_to_ctrl(edit, "DarkMode_CFD");

        let btn_cls = to_wide("BUTTON");
        let ok_w = to_wide("确定");
        let cancel_w = to_wide("取消");
        let btn_w = scale_i32(80, dpi);
        let btn_h = scale_i32(30, dpi);
        let btn_y = (ch - pad - btn_h).max(scale_i32(82, dpi));

        let btn_ok = CreateWindowExW(
            Default::default(),
            PCWSTR(btn_cls.as_ptr()),
            PCWSTR(ok_w.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            cw - pad - btn_w * 2 - scale_i32(8, dpi),
            btn_y,
            btn_w,
            btn_h,
            dlg,
            HMENU(IDC_BTN_OK as *mut c_void),
            hinst,
            None,
        )
        .ok()?;
        let btn_cancel = CreateWindowExW(
            Default::default(),
            PCWSTR(btn_cls.as_ptr()),
            PCWSTR(cancel_w.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            cw - pad - btn_w,
            btn_y,
            btn_w,
            btn_h,
            dlg,
            HMENU(IDC_BTN_CANCEL as *mut c_void),
            hinst,
            None,
        )
        .ok()?;
        apply_dark_theme_to_ctrl(btn_ok, "DarkMode_Explorer");
        apply_dark_theme_to_ctrl(btn_cancel, "DarkMode_Explorer");

        for ctrl in [lbl, edit, btn_ok, btn_cancel] {
            SendMessageW(ctrl, WM_SETFONT, WPARAM(font_guard.raw() as usize), LPARAM(1));
        }
        SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(-1));

        INPUT_STATE.with(|s| {
            *s.borrow_mut() = Some(InputDialogState {
                edit_hwnd: edit,
                dlg_bg_brush: HBRUSH(dlg_brush_guard.raw()),
                edit_bg_brush: HBRUSH(edit_brush_guard.raw()),
                allow_empty,
                result: None,
                done: false,
            });
        });

        let has_owner = !owner.0.is_null();
        if has_owner {
            let _ = EnableWindow(owner, false);
        }
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetWindowPos(dlg, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE);
        let _ = SetFocus(edit);

        let mut msg = MSG::default();
        loop {
            let is_done = INPUT_STATE.with(|s| s.borrow().as_ref().map(|st| st.done).unwrap_or(true));
            if is_done {
                break;
            }
            let ret = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if ret.0 <= 0 {
                if ret.0 == 0 {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            if msg.message == WM_KEYDOWN {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                if ctrl && msg.wParam.0 == b'A' as usize && msg.hwnd == edit {
                    SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(-1));
                    continue;
                }
                if !is_ime_composing(edit) {
                    if msg.wParam.0 == VK_RETURN.0 as usize {
                        SendMessageW(dlg, WM_COMMAND, WPARAM(IDC_BTN_OK), LPARAM(0));
                        continue;
                    } else if msg.wParam.0 == VK_ESCAPE.0 as usize {
                        SendMessageW(dlg, WM_COMMAND, WPARAM(IDC_BTN_CANCEL), LPARAM(0));
                        continue;
                    }
                }
            }
            if IsDialogMessageW(dlg, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if has_owner {
            let _ = EnableWindow(owner, true);
        }
        INPUT_STATE.with(|s| s.borrow_mut().take().and_then(|st| st.result))
    }
}

unsafe extern "system" fn input_dlg_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            if GetClientRect(hwnd, &mut rc).is_ok() {
                let brush = INPUT_STATE.with(|s| {
                    s.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|st| st.dlg_bg_brush))
                });
                if let Some(bg) = brush {
                    windows::Win32::Graphics::Gdi::FillRect(hdc, &rc, bg);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            SetTextColor(hdc, DARK_TEXT_FG);
            SetBkColor(hdc, DARK_DLG_BG);
            let brush = INPUT_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.dlg_bg_brush))
            });
            if let Some(bg) = brush {
                return LRESULT(bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            SetTextColor(hdc, DARK_TEXT_FG);
            SetBkColor(hdc, DARK_EDIT_BG);
            let brush = INPUT_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.edit_bg_brush))
            });
            if let Some(bg) = brush {
                return LRESULT(bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == IDC_BTN_OK || id == IDOK.0 as usize {
                // 先提取 edit_hwnd 释放 RefCell 借用，再同步调 WM_GETTEXT（彻底消除重入 BorrowMutError）
                let edit_opt = INPUT_STATE.with(|s| {
                    s.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|st| st.edit_hwnd))
                });
                if let Some(edit_hwnd) = edit_opt {
                    let text = get_window_title(edit_hwnd);
                    INPUT_STATE.with(|s| {
                        if let Ok(mut g) = s.try_borrow_mut() {
                            if let Some(st) = g.as_mut() {
                                st.result = dialog_submit_result(&text, st.allow_empty);
                                st.done = true;
                            }
                        }
                    });
                }
                return LRESULT(0);
            } else if id == IDC_BTN_CANCEL {
                INPUT_STATE.with(|s| {
                    if let Ok(mut g) = s.try_borrow_mut() {
                        if let Some(st) = g.as_mut() {
                            st.result = None;
                            st.done = true;
                        }
                    }
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE | WM_DESTROY => {
            INPUT_STATE.with(|s| {
                if let Ok(mut g) = s.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.done = true;
                    }
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    })
}

// ============================================================================
// 2. 深色原地就地编辑框（圆角描边无断角、RAII、防重入、WM_QUIT 透传）
// ============================================================================

struct InlineEditState {
    edit_hwnd: HWND,
    bg_brush: HBRUSH,
    border_pen: windows::Win32::Graphics::Gdi::HPEN,
    pen_w: i32,
    corner_px: i32,
    activated_once: bool,
    prev_mouse_down: bool,
    result: Option<String>,
    done: bool,
}

fn read_any_mouse_button_state() -> (bool, bool) {
    unsafe {
        let l = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16;
        let r = GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16;
        let m = GetAsyncKeyState(VK_MBUTTON.0 as i32) as u16;
        let down_now = (l | r | m) & 0x8000 != 0;
        let pressed_since = (l | r | m) & 0x0001 != 0;
        (down_now, pressed_since)
    }
}

fn is_inline_edit_menu_or_helper(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    get_window_class(hwnd) == "#32768" || is_input_helper_window(hwnd)
}

fn should_commit_on_outside_click(
    prev_down: bool,
    down_now: bool,
    pressed_since_last: bool,
    cursor_inside_host: bool,
    is_own_window: bool,
    ime_composing: bool,
    is_helper_or_menu: bool,
) -> bool {
    let fresh_click = (down_now && !prev_down) || (!prev_down && pressed_since_last);
    fresh_click && !cursor_inside_host && !is_own_window && !ime_composing && !is_helper_or_menu
}

fn commit_inline_edit(edit_hwnd: HWND) {
    let text = get_window_title(edit_hwnd).trim().to_string();
    INLINE_EDIT_STATE.with(|s| {
        if let Ok(mut g) = s.try_borrow_mut() {
            if let Some(st) = g.as_mut() {
                st.result = Some(text);
                st.done = true;
            }
        }
    });
}

thread_local! {
    static INLINE_EDIT_STATE: RefCell<Option<InlineEditState>> = const { RefCell::new(None) };
}

pub fn inline_rename_selection_utf16_end(file_name: &str, is_dir: bool) -> isize {
    if is_dir {
        return -1;
    }
    if let Some(dot) = file_name.rfind('.') {
        if dot > 0 && dot + 1 < file_name.len() {
            return file_name[..dot].encode_utf16().count() as isize;
        }
    }
    -1
}

/// 仅在前台为空、属于本进程或为桌面（Progman/WorkerW）时才允许用 AttachThreadInput
/// 临时同步输入队列来激活内联重命名框，避免打断其他正在使用的应用窗口。
fn should_attach_for_inline_edit(fg_is_null: bool, fg_is_self: bool, fg_is_desktop: bool) -> bool {
    fg_is_null || fg_is_self || fg_is_desktop
}

/// 显示内联重命名浮层并确保真实键盘焦点落到子 EDIT 控件上：
/// 从桌面右键新建时前台属于 explorer.exe（Progman/WorkerW），单独调用 SetForegroundWindow
/// 会被 Windows 前台锁静默拒绝；此处先走常规激活，未获前台且处于安全条件时临时
/// AttachThreadInput 同步桌面线程输入队列完成激活并立即解绑。
unsafe fn activate_inline_edit(host: HWND, edit: HWND) -> bool {
    let _ = ShowWindow(host, SW_SHOW);
    let _ = BringWindowToTop(host);
    let _ = SetForegroundWindow(host);

    if GetForegroundWindow() != host {
        let fg = GetForegroundWindow();
        let mut fg_pid = 0u32;
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, Some(&mut fg_pid))
        } else {
            0
        };
        let allow_attach = should_attach_for_inline_edit(
            fg.0.is_null(),
            fg_pid == std::process::id(),
            is_desktop_foreground(),
        );
        if allow_attach {
            let _attach_guard = AttachThreadInputGuard::attach(fg_tid);
            let _ = SetWindowPos(host, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            let _ = BringWindowToTop(host);
            let _ = SetForegroundWindow(host);
            let _ = SetActiveWindow(host);
            let _ = SetFocus(edit);
        }
    }

    if GetForegroundWindow() == host && GetFocus() != edit {
        let _ = SetActiveWindow(host);
        let _ = SetFocus(edit);
    }
    GetFocus() == edit
}

pub fn run_inline_text_edit(
    owner: HWND,
    screen_rect: RECT,
    initial_text: &str,
    select_utf16_end: isize,
    center_align: bool,
    font_size_dip: i32,
    bold: bool,
) -> Option<String> {
    if INLINE_EDIT_STATE.with(|s| s.borrow().is_some()) {
        return None;
    }

    unsafe {
        register_window_class(
            INLINE_EDIT_CLASS,
            Some(inline_edit_host_proc),
            Default::default(),
            true,
        );
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(INLINE_EDIT_CLASS);
        let dpi = get_window_dpi(owner);
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let min_w = scale_i32(110, dpi);
        let edge_pad = scale_i32(4, dpi);
        let w = (screen_rect.right - screen_rect.left)
            .max(min_w)
            .min((rc_mon.right - rc_mon.left - scale_i32(16, dpi)).max(min_w));
        let h = (screen_rect.bottom - screen_rect.top).max(scale_i32(26, dpi));
        let left = screen_rect.left.clamp(
            rc_mon.left + edge_pad,
            (rc_mon.right - w - edge_pad).max(rc_mon.left + edge_pad),
        );
        let top = screen_rect.top.clamp(
            rc_mon.top + edge_pad,
            (safe_bottom - h - edge_pad).max(rc_mon.top + edge_pad),
        );

        let host_guard = OwnedHwnd(
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                left,
                top,
                w,
                h,
                owner,
                None,
                hinst,
                None,
            )
            .ok()?,
        );
        let host = host_guard.get();

        let corner_pref = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(
            host,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_pref as *const _ as *const c_void,
            std::mem::size_of_val(&corner_pref) as u32,
        );

        let pad_x = scale_i32(7, dpi);
        let font_px = scale_i32(font_size_dip, dpi);
        let min_eh = scale_i32(16, dpi);
        let v_pad = scale_i32(4, dpi);
        let edit_h = (font_px + scale_i32(5, dpi)).clamp(min_eh, (h - v_pad).max(min_eh));
        let edit_y = ((h - edit_h) / 2).max(scale_i32(2, dpi));
        let mut edit_style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if center_align {
            edit_style |= WINDOW_STYLE(ES_CENTER as u32);
        }

        let edit_cls = to_wide("EDIT");
        let val_w = to_wide(initial_text);
        let edit = CreateWindowExW(
            Default::default(),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            edit_style,
            pad_x,
            edit_y,
            (w - pad_x * 2).max(scale_i32(40, dpi)),
            edit_h,
            host,
            None,
            hinst,
            None,
        )
        .ok()?;
        apply_dark_theme_to_ctrl(edit, "DarkMode_CFD");

        let font_guard = create_ui_font(font_px, bold);
        SendMessageW(edit, WM_SETFONT, WPARAM(font_guard.raw() as usize), LPARAM(1));
        SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(select_utf16_end));

        let bg_brush_guard = OwnedGdiObj(CreateSolidBrush(DARK_DLG_BG).into());
        let pen_w = scale_i32(1, dpi).max(1);
        let pen_guard = OwnedGdiObj(CreatePen(PS_SOLID, pen_w, ACCENT_BORDER).into());
        let corner_px = scale_i32(8, dpi);

        // 先读取并消费历史按下位，避免把唤起前点击误判为框外点击
        let (initial_mouse_down, _) = read_any_mouse_button_state();

        INLINE_EDIT_STATE.with(|s| {
            *s.borrow_mut() = Some(InlineEditState {
                edit_hwnd: edit,
                bg_brush: HBRUSH(bg_brush_guard.raw()),
                border_pen: windows::Win32::Graphics::Gdi::HPEN(pen_guard.raw()),
                pen_w,
                corner_px,
                activated_once: false,
                prev_mouse_down: initial_mouse_down,
                result: None,
                done: false,
            });
        });

        let _ = activate_inline_edit(host, edit);
        SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(select_utf16_end));
        let _ = SetTimer(host, TIMER_INLINE_EDIT_WATCH, 40, None);

        let mut msg = MSG::default();
        loop {
            let done =
                INLINE_EDIT_STATE.with(|s| s.borrow().as_ref().map(|st| st.done).unwrap_or(true));
            if done {
                break;
            }
            let ret = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if ret.0 <= 0 {
                if ret.0 == 0 {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            if msg.message == WM_KEYDOWN {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                if ctrl && msg.wParam.0 == b'A' as usize && msg.hwnd == edit {
                    SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(-1));
                    continue;
                }
                if !is_ime_composing(edit) {
                    if msg.wParam.0 == VK_RETURN.0 as usize {
                        let edit_opt = INLINE_EDIT_STATE.with(|s| {
                            s.try_borrow()
                                .ok()
                                .and_then(|g| g.as_ref().map(|st| st.edit_hwnd))
                        });
                        if let Some(eh) = edit_opt {
                            commit_inline_edit(eh);
                        }
                        continue;
                    } else if msg.wParam.0 == VK_ESCAPE.0 as usize {
                        INLINE_EDIT_STATE.with(|s| {
                            if let Ok(mut g) = s.try_borrow_mut() {
                                if let Some(st) = g.as_mut() {
                                    st.result = None;
                                    st.done = true;
                                }
                            }
                        });
                        continue;
                    }
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(host, TIMER_INLINE_EDIT_WATCH);
        INLINE_EDIT_STATE.with(|s| s.borrow_mut().take().and_then(|st| st.result))
    }
}

unsafe fn paint_inline_edit_frame(hwnd: HWND, hdc: HDC) -> bool {
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc).is_err() {
        return false;
    }
    let state = INLINE_EDIT_STATE.with(|s| {
        s.try_borrow().ok().and_then(|g| {
            g.as_ref()
                .map(|st| (st.bg_brush, st.border_pen, st.pen_w, st.corner_px))
        })
    });
    let Some((bg, pen, pen_w, corner_px)) = state else {
        return false;
    };
    windows::Win32::Graphics::Gdi::FillRect(hdc, &rc, bg);
    let old_pen = SelectObject(hdc, pen);
    let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    // 按画笔粗细内缩，避免高 DPI 下右下边被客户区裁剪一半显得四边粗细不均
    let half = pen_w / 2;
    let _ = RoundRect(
        hdc,
        rc.left + half,
        rc.top + half,
        (rc.right - half).max(rc.left + half + 1),
        (rc.bottom - half).max(rc.top + half + 1),
        corner_px,
        corner_px,
    );
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    true
}

unsafe extern "system" fn inline_edit_host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            if paint_inline_edit_frame(hwnd, hdc) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let hdc = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = paint_inline_edit_frame(hwnd, hdc);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            SetTextColor(hdc, DARK_TEXT_FG);
            SetBkColor(hdc, DARK_DLG_BG);
            let brush = INLINE_EDIT_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.bg_brush))
            });
            if let Some(bg) = brush {
                return LRESULT(bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            let edit_opt = INLINE_EDIT_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().filter(|st| !st.done).map(|st| st.edit_hwnd))
            });
            if let Some(eh) = edit_opt {
                if !eh.0.is_null() && IsWindow(eh).as_bool() {
                    let _ = SetFocus(eh);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_INLINE_EDIT_WATCH {
                let (down_now, pressed_since) = read_any_mouse_button_state();
                let snapshot = INLINE_EDIT_STATE.with(|s| {
                    s.try_borrow_mut().ok().and_then(|mut g| {
                        let st = g.as_mut()?;
                        if st.done {
                            return None;
                        }
                        let prev = st.prev_mouse_down;
                        st.prev_mouse_down = down_now;
                        Some((st.edit_hwnd, prev))
                    })
                });
                if let Some((eh, prev_down)) = snapshot {
                    let mut pt = POINT::default();
                    let mut host_rc = RECT::default();
                    let inside = if GetCursorPos(&mut pt).is_ok()
                        && GetWindowRect(hwnd, &mut host_rc).is_ok()
                    {
                        PtInRect(&host_rc, pt).as_bool()
                    } else {
                        true
                    };
                    let hit = WindowFromPoint(pt);
                    let hit_root = if !hit.0.is_null() {
                        let r = GetAncestor(hit, GA_ROOT);
                        if r.0.is_null() { hit } else { r }
                    } else {
                        HWND::default()
                    };
                    let is_own = hit == hwnd || hit == eh || hit_root == hwnd;
                    let is_helper_or_menu =
                        is_inline_edit_menu_or_helper(hit) || is_inline_edit_menu_or_helper(hit_root);
                    let ime_comp = !eh.0.is_null() && IsWindow(eh).as_bool() && is_ime_composing(eh);
                    if should_commit_on_outside_click(
                        prev_down,
                        down_now,
                        pressed_since,
                        inside,
                        is_own,
                        ime_comp,
                        is_helper_or_menu,
                    ) {
                        commit_inline_edit(eh);
                    }
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE => {
            let state = wparam.0 & 0xFFFF;
            if state != 0 {
                let edit_opt = INLINE_EDIT_STATE.with(|s| {
                    s.try_borrow_mut().ok().and_then(|mut g| {
                        g.as_mut().map(|st| {
                            st.activated_once = true;
                            if !st.done {
                                Some(st.edit_hwnd)
                            } else {
                                None
                            }
                        })
                    })
                })
                .flatten();
                if let Some(eh) = edit_opt {
                    if !eh.0.is_null() && IsWindow(eh).as_bool() && GetFocus() != eh {
                        let _ = SetFocus(eh);
                    }
                }
            } else {
                // 失焦前先检测是否切向 IME 候选窗、Win+. 表情面板、Win+V 剪贴板或正处于组字态；若是则免疫不误提交
                let next_hwnd = HWND(lparam.0 as *mut c_void);
                let fg_hwnd = GetForegroundWindow();
                let commit_hwnd = INLINE_EDIT_STATE.with(|s| {
                    s.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().filter(|st| st.activated_once && !st.done).map(|st| st.edit_hwnd))
                });
                if let Some(eh) = commit_hwnd {
                    if is_ime_composing(eh)
                        || is_input_helper_window(next_hwnd)
                        || is_input_helper_window(fg_hwnd)
                    {
                        return LRESULT(0);
                    }
                    commit_inline_edit(eh);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            INLINE_EDIT_STATE.with(|s| {
                if let Ok(mut g) = s.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.done = true;
                    }
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_rename_selection_selects_stem_only_for_files_and_all_for_dirs() {
        assert_eq!(inline_rename_selection_utf16_end("report.pdf", false), 6);
        assert_eq!(inline_rename_selection_utf16_end("中文.docx", false), 2);
        assert_eq!(inline_rename_selection_utf16_end(".gitignore", false), -1);
        assert_eq!(inline_rename_selection_utf16_end("v1.2", true), -1);
    }

    #[test]
    fn dialog_submit_result_respects_allow_empty_flag() {
        assert_eq!(dialog_submit_result("   ", false), None);
        assert_eq!(dialog_submit_result("", false), None);
        assert_eq!(dialog_submit_result("  AI  ", false), Some("AI".to_string()));
        assert_eq!(dialog_submit_result("   ", true), Some(String::new()));
        assert_eq!(dialog_submit_result("", true), Some(String::new()));
        assert_eq!(dialog_submit_result("  工具  ", true), Some("工具".to_string()));
    }

    #[test]
    fn should_attach_for_inline_edit_only_targets_null_self_or_desktop() {
        assert!(should_attach_for_inline_edit(true, false, false));
        assert!(should_attach_for_inline_edit(false, true, false));
        assert!(should_attach_for_inline_edit(false, false, true));
        assert!(!should_attach_for_inline_edit(false, false, false));
    }

    #[test]
    fn should_commit_on_outside_click_respects_edge_ime_and_menus() {
        // 首次点击框外（桌面/其他窗口）：立即提交
        assert!(should_commit_on_outside_click(false, true, false, false, false, false, false));
        // 极快轻点（轮询时已松开但 pressed_since_last 为真）：立即提交
        assert!(should_commit_on_outside_click(false, false, true, false, false, false, false));
        // 持续按住（例如从框内拖出划选文本）：不误提交
        assert!(!should_commit_on_outside_click(true, true, true, false, false, false, false));
        // 点击框内或自身边框：不提交
        assert!(!should_commit_on_outside_click(false, true, false, true, false, false, false));
        assert!(!should_commit_on_outside_click(false, true, false, false, true, false, false));
        // IME 组字态或点在候选窗/右键菜单上：不误提交
        assert!(!should_commit_on_outside_click(false, true, false, false, false, true, false));
        assert!(!should_commit_on_outside_click(false, true, false, false, false, false, true));
    }

    #[test]
    fn activate_inline_edit_focuses_edit_child_and_forwards_host_focus() {
        use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;

        unsafe {
            register_window_class(
                INLINE_EDIT_CLASS,
                Some(inline_edit_host_proc),
                Default::default(),
                true,
            );
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let owner_cls = to_wide("STATIC");
            let owner_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(owner_cls.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    -2000,
                    -2000,
                    120,
                    80,
                    None,
                    None,
                    hinst,
                    None,
                )
                .unwrap(),
            );
            let host_cls = to_wide(INLINE_EDIT_CLASS);
            let host_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    PCWSTR(host_cls.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    -2000,
                    -2000,
                    160,
                    32,
                    owner_guard.get(),
                    None,
                    hinst,
                    None,
                )
                .unwrap(),
            );
            let edit_cls = to_wide("EDIT");
            let init = to_wide("New Folder");
            let edit = CreateWindowExW(
                Default::default(),
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR(init.as_ptr()),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                4,
                4,
                150,
                24,
                host_guard.get(),
                None,
                hinst,
                None,
            )
            .unwrap();
            let bg = OwnedGdiObj(CreateSolidBrush(DARK_DLG_BG).into());
            let pen = OwnedGdiObj(CreatePen(PS_SOLID, 1, ACCENT_BORDER).into());
            INLINE_EDIT_STATE.with(|s| {
                *s.borrow_mut() = Some(InlineEditState {
                    edit_hwnd: edit,
                    bg_brush: HBRUSH(bg.raw()),
                    border_pen: windows::Win32::Graphics::Gdi::HPEN(pen.raw()),
                    pen_w: 1,
                    corner_px: 4,
                    activated_once: false,
                    prev_mouse_down: false,
                    result: None,
                    done: false,
                });
            });

            let focused = activate_inline_edit(host_guard.get(), edit);
            assert!(focused, "activate_inline_edit 后子 EDIT 控件应获得真实键盘焦点");
            assert_eq!(GetFocus(), edit);

            // 验证点击或激活 host 边框时 WM_SETFOCUS 会把焦点转发回子 EDIT
            let _ = SetFocus(host_guard.get());
            assert_eq!(GetFocus(), edit);

            INLINE_EDIT_STATE.with(|s| {
                let _ = s.borrow_mut().take();
            });
        }
    }
}
