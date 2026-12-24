pub mod drag_drop;
pub mod process;
pub mod shell;
pub mod system;
pub mod zorder;

pub use drag_drop::{
    is_point_over_desktop_wallpaper_ignoring, start_system_file_drag_many_ignoring,
};
pub use process::{
    find_running_processes_for_target, get_process_exe_path_cached, get_window_uwp_identity,
    terminate_app_processes, TargetProcessInfo,
};
pub use shell::{
    empty_recycle_bin, extract_dropped_files, is_desktop_icons_visible,
    is_fullscreen_exclusive_active, is_generic_shared_dir, known_public_desktop_dir,
    open_in_explorer_select, pick_file_dialog, pick_folder_dialog, query_recycle_bin_item_count,
    resolve_aumid_to_installed_exe, resolve_effective_exe, resolve_effective_exe_with_origin,
    resolve_lnk_aumid, resolve_verified_direct_exe, resolve_windowsapps_aumid_and_exe,
    restore_desktop_icons_with_retry, set_desktop_icons_visible, set_desktop_icons_visible_fast,
    shell_open, shell_open_as_admin, supports_run_as_admin, ResolvedExeOrigin,
};
pub use system::{
    detect_legacy_autostart_target, invalidate_taskbar_auto_hide_cache, is_autostart_enabled,
    is_taskbar_auto_hide_enabled, move_file_cross_volume_no_overwrite, move_file_no_overwrite,
    primary_monitor_and_dock_bottom, primary_monitor_taskbar_metrics, set_autostart,
    unique_dest_path,
};
pub use zorder::{
    compute_attach_thread_ids, effective_foreground_app_window, inspect_desktop_layer_z_order,
    is_desktop_foreground, is_shell_menu_or_search_foreground, is_window_raising,
    is_window_topmost, lowest_visible_external_app_above_desktop_cached, place_window_at_z_anchor,
    place_window_in_desktop_layer_rect, place_windows_in_z_chain, show_window_at_z_anchor,
    sink_window_to_bottom, AttachThreadInputGuard,
};

use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, POINT};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
    DWMWA_EXCLUDED_FROM_PEEK, DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetWindowTextLengthW, GetWindowTextW, MessageBoxW, IDYES,
    MB_ICONQUESTION, MB_OK, MB_YESNO,
};

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn from_wide_slice(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..len])
        .to_string_lossy()
        .into_owned()
}

pub fn get_window_dpi(hwnd: HWND) -> f32 {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        if dpi == 0 {
            96.0
        } else {
            dpi as f32
        }
    }
}

pub fn scale_f32(val: f32, dpi: f32) -> f32 {
    val * (dpi / 96.0)
}

pub fn scale_i32(val: i32, dpi: f32) -> i32 {
    ((val as f32) * (dpi / 96.0)).round() as i32
}

pub fn unscale_i32(px: i32, dpi: f32) -> i32 {
    ((px as f32) * (96.0 / dpi)).round() as i32
}

pub fn get_window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let alloc = (len as usize).saturating_add(1);
        let mut buf = vec![0u16; alloc];
        let written = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        let clamped = written.min(buf.len());
        from_wide_slice(&buf[..clamped])
    }
}

pub fn get_window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let len = (GetClassNameW(hwnd, &mut buf).max(0) as usize).min(buf.len());
        from_wide_slice(&buf[..len])
    }
}

pub fn get_cursor_in_client(hwnd: HWND) -> Option<POINT> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
            Some(pt)
        } else {
            None
        }
    }
}

pub fn confirm_dialog(owner: HWND, title: &str, text: &str) -> bool {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(
            owner,
            PCWSTR(b.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

pub fn info_dialog(owner: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(owner, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK);
    }
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut c_void,
    cb_data: usize,
}

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

/// 建窗时一次性配置纯硬件 Premultiplied Alpha 透明底板（取消多余的每改透明度重复 DWM 调用）
pub fn configure_transparent_window(hwnd: HWND, exclude_from_peek: bool) {
    static SWCA_CACHE: OnceLock<Option<SetWindowCompositionAttributeFn>> = OnceLock::new();

    unsafe {
        let ncrp = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &ncrp as *const _ as *const c_void,
            std::mem::size_of_val(&ncrp) as u32,
        );

        let corner = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            std::mem::size_of_val(&corner) as u32,
        );

        let no_border = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &no_border as *const _ as *const c_void,
            std::mem::size_of_val(&no_border) as u32,
        );

        if exclude_from_peek {
            let yes = BOOL(1);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_EXCLUDED_FROM_PEEK,
                &yes as *const _ as *const c_void,
                std::mem::size_of_val(&yes) as u32,
            );
        }

        let swca_opt = *SWCA_CACHE.get_or_init(|| {
            let user32_w = to_wide("user32.dll");
            let module = GetModuleHandleW(PCWSTR(user32_w.as_ptr())).ok()?;
            let proc_name = b"SetWindowCompositionAttribute\0";
            GetProcAddress(module, PCSTR(proc_name.as_ptr()))
                .map(|f| std::mem::transmute::<_, SetWindowCompositionAttributeFn>(f))
        });

        if let Some(swca) = swca_opt {
            let mut policy = AccentPolicy {
                accent_state: 0, // ACCENT_DISABLED -> 纯净真 Alpha 透明
                accent_flags: 0,
                gradient_color: 0,
                animation_id: 0,
            };
            let mut data = WindowCompositionAttribData {
                attrib: 19,
                pv_data: &mut policy as *mut _ as *mut c_void,
                cb_data: std::mem::size_of::<AccentPolicy>(),
            };
            let _ = swca(hwnd, &mut data);
        }
    }
}

/// 启用 Windows 10/11 原生深色右键菜单主题（uxtheme.dll ordinal 135/136），与暗色毛玻璃界面浑然一体
pub fn enable_dark_menus() {
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();

    unsafe {
        let dll = to_wide("uxtheme.dll");
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return;
        };
        if let Some(f) = GetProcAddress(hmod, PCSTR(135usize as *const u8)) {
            let set_mode: SetPreferredAppModeFn = std::mem::transmute(f);
            // ForceDark = 2：即便系统处于浅色模式，暗色玻璃上的右键菜单也保持一致深色
            let _ = set_mode(2);
        }
        if let Some(f) = GetProcAddress(hmod, PCSTR(136usize as *const u8)) {
            let flush: FlushMenuThemesFn = std::mem::transmute(f);
            flush();
        }
    }
}

/// Windows 资源管理器同款自然排序（支持数字自然序如 2 < 10 及中文系统本地序），失败时自动降级为小写字典序
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    type StrCmpLogicalWFn = unsafe extern "system" fn(PCWSTR, PCWSTR) -> i32;
    static FN_CACHE: OnceLock<Option<StrCmpLogicalWFn>> = OnceLock::new();

    let func = *FN_CACHE.get_or_init(|| unsafe {
        let dll = to_wide("shlwapi.dll");
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return None;
        };
        let proc = b"StrCmpLogicalW\0";
        GetProcAddress(hmod, PCSTR(proc.as_ptr()))
            .map(|f| std::mem::transmute::<_, StrCmpLogicalWFn>(f))
    });

    if let Some(cmp_fn) = func {
        // 常见文件名长度 < 256 直接走栈缓冲，大目录排序零堆分配
        let mut stack_a = [0u16; 256];
        let mut stack_b = [0u16; 256];
        let heap_a: Vec<u16>;
        let heap_b: Vec<u16>;

        let ptr_a = {
            let mut n = 0usize;
            let mut overflow = false;
            for u in a.encode_utf16() {
                if n + 1 < stack_a.len() {
                    stack_a[n] = u;
                    n += 1;
                } else {
                    overflow = true;
                    break;
                }
            }
            if !overflow {
                stack_a[n] = 0;
                stack_a.as_ptr()
            } else {
                heap_a = to_wide(a);
                heap_a.as_ptr()
            }
        };
        let ptr_b = {
            let mut n = 0usize;
            let mut overflow = false;
            for u in b.encode_utf16() {
                if n + 1 < stack_b.len() {
                    stack_b[n] = u;
                    n += 1;
                } else {
                    overflow = true;
                    break;
                }
            }
            if !overflow {
                stack_b[n] = 0;
                stack_b.as_ptr()
            } else {
                heap_b = to_wide(b);
                heap_b.as_ptr()
            }
        };
        let r = unsafe { cmp_fn(PCWSTR(ptr_a), PCWSTR(ptr_b)) };
        return r.cmp(&0);
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}
