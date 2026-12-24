use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Shell::{DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, LoadCursorW, SetCursor, HTCLIENT, HTTRANSPARENT, IDC_SIZEALL,
    WM_CAPTURECHANGED, WM_DESTROY, WM_DPICHANGED, WM_DROPFILES, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP,
    WM_SETCURSOR, WM_TIMER, WM_WINDOWPOSCHANGING,
};

use crate::app_msg::{TIMER_DOCK_ANIM, TIMER_DOCK_DEMOTE_Z};
use crate::tracker::toggle_or_focus_windows;
use crate::util::display_name_for_entry;
use crate::win32::{extract_dropped_files, get_window_dpi, shell_open};
use crate::win32_raii::{
    catch_wndproc, handle_desktop_z_order_changing, handle_empty_paint, unpack_lparam_xy,
};

use super::menu::{run_dock_context_menu, DockContextMenuSnapshot};
use super::DockClickAction;

fn dispatch_dock_click_action(action: DockClickAction) {
    match action {
        DockClickAction::None => {}
        DockClickAction::Launch { target, args } => {
            shell_open(&target, &args);
        }
        DockClickAction::FocusWindows {
            windows,
            fallback_target,
        } => {
            if !toggle_or_focus_windows(&windows) {
                if let Some((target, args)) = fallback_target {
                    shell_open(&target, &args);
                }
            }
        }
        DockClickAction::SaveAndRefresh => {
            crate::with_app_mut(|app| {
                let _ = app.save_config_now();
                app.refresh_dock_windows();
            });
        }
        DockClickAction::SaveOnly => {
            crate::with_app_mut(|app| {
                app.mark_config_dirty();
            });
        }
    }
}

pub unsafe extern "system" fn dock_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_WINDOWPOSCHANGING => {
            let allow_topmost = crate::with_app_mut(|app| {
                app.config.dock.always_on_top
                    || app.dock.is_elevated_for_interaction()
                    || app.dock.is_taskbar_popped()
                    || app.dock.is_topmost_active()
            })
            .unwrap_or(false);
            if !allow_topmost {
                return handle_desktop_z_order_changing(hwnd, lparam);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCHITTEST => {
            let (sx, sy) = unpack_lparam_xy(lparam);
            let mut pt = POINT {
                x: sx as i32,
                y: sy as i32,
            };
            if ScreenToClient(hwnd, &mut pt).as_bool() {
                let pass_through = crate::with_app_mut(|app| {
                    app.dock.should_hit_transparent(pt.x as f32, pt.y as f32)
                })
                .unwrap_or(false);
                if pass_through {
                    return LRESULT(HTTRANSPARENT as isize);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_lparam_xy(lparam);
            crate::with_app_mut(|app| app.dock.on_mouse_move(&app.gpu, x, y, &mut app.config));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::with_app_mut(|app| {
                app.dock.on_mouse_leave();
                app.schedule_idle_trim();
            });
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_DOCK_ANIM {
                crate::with_app_mut(|app| app.dock.step_animation(&app.gpu, &app.config));
            } else if wparam.0 == TIMER_DOCK_DEMOTE_Z {
                crate::with_app_mut(|app| app.dock.on_demote_timer(&app.config));
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_code = (lparam.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT {
                let unlocked = crate::with_app_mut(|app| !app.config.dock.position_locked)
                    .unwrap_or(false);
                if unlocked {
                    if let Ok(cur) = LoadCursorW(None, IDC_SIZEALL) {
                        let _ = SetCursor(cur);
                        return LRESULT(1);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_lparam_xy(lparam);
            crate::with_app_mut(|app| {
                app.clear_all_selections_except(None);
                app.dock.on_left_down(x, y, app.config.dock.position_locked);
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = unpack_lparam_xy(lparam);
            let act = crate::with_app_mut(|app| app.dock.on_left_up(&app.gpu, x, y, &mut app.config))
                .unwrap_or(DockClickAction::None);
            dispatch_dock_click_action(act);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let need_save =
                crate::with_app_mut(|app| app.dock.on_capture_changed(&app.gpu, &mut app.config))
                    .unwrap_or(false);
            if need_save {
                crate::with_app_mut(|app| {
                    app.mark_config_dirty();
                });
            }
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let (x, y) = unpack_lparam_xy(lparam);
            crate::with_app_mut(|app| {
                app.dock.on_middle_down(x, y, app.config.dock.position_locked);
            });
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let (x, y) = unpack_lparam_xy(lparam);
            let hit = crate::with_app_mut(|app| {
                app.dock.on_middle_up(x, y, app.config.dock.position_locked)
            })
            .flatten();
            if let Some(it) = hit {
                if let Some(target) = &it.target {
                    shell_open(target, &it.args);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = unpack_lparam_xy(lparam);
            let snap = crate::with_app_mut(|app| {
                app.clear_all_selections_except(None);
                app.dock.set_context_menu_open(true);
                DockContextMenuSnapshot {
                    coord_hwnd: app.dock.coord_hwnd,
                    item: app.dock.hit_item(x, y),
                    bg_opacity: app.config.dock.bg_opacity,
                    icon_size: app.config.dock.icon_size,
                    show_running_apps: app.config.dock.show_running_apps,
                    always_on_top: app.config.dock.always_on_top,
                    position_mode: app.config.dock.position_mode,
                    position_locked: app.config.dock.position_locked,
                    has_custom_pos: app.config.dock.custom_x.is_some()
                        && app.config.dock.custom_y.is_some(),
                    clock_enabled: app.config.clock.enabled,
                    saved_layout_at: app.saved_layout_at.clone(),
                }
            });
            if let Some(s) = snap {
                run_dock_context_menu(hwnd, s);
            }
            crate::with_app_mut(|app| {
                app.dock.on_context_menu_closed(&app.config);
            });
            LRESULT(0)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut c_void);
            let files = extract_dropped_files(hdrop);
            DragFinish(hdrop);
            if !files.is_empty() {
                crate::mutate_config_and_refresh_dock(|cfg| {
                    for f in files {
                        let p = std::path::Path::new(&f);
                        let name = display_name_for_entry(p, p.is_dir(), &f);
                        let resolved = crate::win32::resolve_effective_exe(&f);
                        let (norm_target, norm_resolved) =
                            crate::normalize_dock_pin_target(f, resolved);
                        cfg.pin_dock_item(Some(name), norm_target, String::new(), norm_resolved);
                    }
                });
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            crate::with_app_mut(|app| {
                let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as f32;
                let effective_dpi = if new_dpi >= 72.0 {
                    new_dpi
                } else {
                    get_window_dpi(hwnd)
                };
                app.icons.update_dpi(effective_dpi);
                app.dock
                    .on_dpi_or_display_change(&app.gpu, &mut app.icons, &app.config);
            });
            LRESULT(0)
        }
        WM_PAINT => handle_empty_paint(hwnd),
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    })
}
