use std::ffi::c_void;
use std::path::Path;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F2, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetAncestor, GetClassNameW, GetCursorPos, GetWindowRect, KillTimer,
    LoadCursorW, SetCursor, WindowFromPoint, GA_ROOT, WM_CAPTURECHANGED, WM_DESTROY,
    WM_DPICHANGED, WM_DROPFILES, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
    WM_WINDOWPOSCHANGING,
};

use crate::app_msg::TIMER_BOX_AUTOSCROLL;
use crate::config::BoxMode;
use crate::shell_ops::{clipboard_set_files, clipboard_set_quoted_paths};
use crate::ui::text_input::run_inline_text_edit;
use crate::util::normalize_path;
use crate::win32::{
    extract_dropped_files, get_cursor_in_client, get_window_dpi,
    is_point_over_desktop_wallpaper_ignoring, scale_f32, shell_open,
    start_system_file_drag_many_ignoring,
};
use crate::win32_raii::{
    activate_desktop_window, catch_wndproc, handle_desktop_z_order_changing, handle_empty_paint,
    unpack_lparam_xy,
};

use super::file_ops::{
    handle_drop_into_box_at, paste_into_box, run_new_item_popup_menu, start_inline_rename_in_box,
};
use super::interaction::header_btn_tooltip_text;
use super::menu::{run_box_context_menu, BoxContextMenuSnapshot};
use super::{
    BoxDblClickAction, BoxLeftDownAction, BoxMouseMoveOutcome, CrossDropTarget, DesktopBoxWindow,
    HeaderBtn, ACTIVE_DRAG_SOURCE_BOX, ACTIVE_DRAG_SOURCE_PAIRS, HEADER_HEIGHT_DIP,
};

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

fn build_menu_snapshot(
    app: &crate::AppRuntime,
    bx_idx: usize,
    cfg_idx: usize,
    hit_entry: Option<(usize, super::BoxEntry)>,
    anchor_pt: Option<POINT>,
) -> BoxContextMenuSnapshot {
    let bcfg = &app.config.boxes[cfg_idx];
    let hit_is_pinned_dock = hit_entry
        .as_ref()
        .map(|(_, e)| {
            app.config
                .dock
                .pinned
                .iter()
                .any(|p| normalize_path(&p.target) == e.norm_target)
        })
        .unwrap_or(false);
    let other_move_boxes = app
        .boxes
        .iter()
        .filter_map(|ob| {
            if ob.id == bcfg.id {
                return None;
            }
            let oc = app.config.boxes.iter().find(|c| c.id == ob.id)?;
            let label = match oc.mode {
                BoxMode::Folder => format!("{}（移动文件）", oc.title),
                _ => oc.title.clone(),
            };
            Some((ob.hwnd, label, oc.mode))
        })
        .collect();

    let batch_items: Vec<(Option<String>, String)> = if hit_entry.is_some() {
        let global: Vec<(Option<String>, String)> = app
            .collect_all_selected_items()
            .into_iter()
            .map(|(sid, e)| (sid, e.target))
            .collect();
        if global.is_empty() {
            hit_entry
                .as_ref()
                .map(|(_, e)| vec![(Some(bcfg.id.clone()), e.target.clone())])
                .unwrap_or_default()
        } else {
            global
        }
    } else {
        Vec::new()
    };

    BoxContextMenuSnapshot {
        coord_hwnd: app.boxes[bx_idx].coord_hwnd,
        box_id: bcfg.id.clone(),
        box_title: bcfg.title.clone(),
        box_mode: bcfg.mode,
        view_mode: bcfg.view_mode,
        icon_size: bcfg.icon_size,
        accent: bcfg.accent,
        opacity: bcfg.opacity,
        collapsed: bcfg.collapsed,
        sort_by: bcfg.sort_by,
        sort_ascending: bcfg.sort_ascending,
        folders_first: bcfg.folders_first,
        show_type_badge: bcfg.show_type_badge,
        show_item_count: bcfg.show_item_count,
        show_extensions: bcfg.show_extensions,
        show_dot_files: bcfg.show_dot_files,
        entry_count: app.boxes[bx_idx].entries.len(),
        folder_path: bcfg.folder_path.clone(),
        hit_entry,
        batch_items,
        hit_is_pinned_dock,
        other_move_boxes,
        saved_layout_at: app.saved_layout_at.clone(),
        anchor_pt,
    }
}

pub unsafe extern "system" fn box_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_WINDOWPOSCHANGING => handle_desktop_z_order_changing(hwnd, lparam),
        WM_SETCURSOR => {
            let resize_cur = crate::with_app_mut(|app| {
                let pos = get_cursor_in_client(hwnd)?;
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let cfg = &app.config.boxes[cfg_idx];
                app.boxes[bx_idx].active_resize_cursor(pos.x as f32, pos.y as f32, cfg)
            })
            .flatten();
            if let Some(cur_id) = resize_cur {
                if let Ok(cur) = LoadCursorW(None, cur_id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_lparam_xy(lparam);
            let external_ole_drag = crate::with_app_mut(|app| {
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let mut others = Vec::new();
                if app.boxes[bx_idx].is_window_move_or_resize() && app.boxes_visible {
                    for (i, ob) in app.boxes.iter().enumerate() {
                        if i != bx_idx && ob.is_visible() {
                            let mut r = RECT::default();
                            if GetWindowRect(ob.hwnd, &mut r).is_ok() {
                                others.push(r);
                            }
                        }
                    }
                }
                let prev_btn = app.boxes[bx_idx].hovered_btn;
                let outcome = {
                    let cfg = &mut app.config.boxes[cfg_idx];
                    app.boxes[bx_idx].on_mouse_move(&app.gpu, &mut app.icons, x, y, cfg, &others)
                };

                // 标题栏按钮悬停延时 Tooltip
                let cur_btn = app.boxes[bx_idx].hovered_btn;
                if cur_btn != prev_btn {
                    let cfg = &app.config.boxes[cfg_idx];
                    if cur_btn == HeaderBtn::None || app.boxes[bx_idx].is_dragging() {
                        app.clear_header_tooltip();
                    } else if let (Some(text), Some(rect)) = (
                        header_btn_tooltip_text(cur_btn, cfg.view_mode, cfg.collapsed),
                        app.boxes[bx_idx].header_btn_screen_rect(cur_btn),
                    ) {
                        app.schedule_header_tooltip(hwnd, text, rect, app.boxes[bx_idx].dpi);
                    }
                }

                match outcome {
                    BoxMouseMoveOutcome::None => None,
                    BoxMouseMoveOutcome::Guides(lines, dpi) => {
                        app.clear_header_tooltip();
                        app.guides.show_lines(&app.gpu, &lines, dpi);
                        None
                    }
                    BoxMouseMoveOutcome::BackToSourceBox => {
                        app.drag_ghost.hide();
                        app.clear_all_box_drop_indicators();
                        None
                    }
                    BoxMouseMoveOutcome::CrossDragUpdate {
                        cursor,
                        dpi,
                        target,
                        name,
                    } => {
                        app.clear_header_tooltip();
                        // 若跨格子多选后开始拖出，自动把其他格子/自由图标里已选中的项一并捎带
                        let extra_items: Vec<(String, super::BoxEntry)> = app
                            .collect_all_selected_items()
                            .into_iter()
                            .filter(|(sid, _)| sid.as_deref() != Some(app.boxes[bx_idx].id.as_str()))
                            .map(|(sid, e)| (sid.unwrap_or_default(), e))
                            .collect();
                        if !extra_items.is_empty() {
                            app.boxes[bx_idx].attach_extra_cross_drag_items(extra_items);
                        }
                        let total_count = app.boxes[bx_idx].cross_drag_items.len().max(1);
                        let hovered_box = app.update_box_drop_indicator_at(cursor, Some(bx_idx));
                        let over_dock = if hovered_box.is_none() && app.dock.is_visible() {
                            let mut dr = RECT::default();
                            GetWindowRect(app.dock.hwnd, &mut dr).is_ok()
                                && cursor.x >= dr.left
                                && cursor.x <= dr.right
                                && cursor.y >= dr.top
                                && cursor.y <= dr.bottom
                        } else {
                            false
                        };
                        let ignore = app.wallpaper_ignore_hwnds(&[]);
                        let over_wallpaper = if hovered_box.is_none() && !over_dock {
                            is_point_over_desktop_wallpaper_ignoring(cursor, &ignore)
                        } else {
                            false
                        };
                        let under_taskbar = if hovered_box.is_none() && !over_dock && !over_wallpaper
                        {
                            is_taskbar_window(WindowFromPoint(cursor))
                        } else {
                            false
                        };

                        if hovered_box.is_some() || over_dock || over_wallpaper || under_taskbar {
                            app.boxes[bx_idx].cross_drag_ext_since = None;
                            app.drag_ghost.show_at(
                                &app.gpu,
                                &mut app.icons,
                                &target,
                                &name,
                                total_count,
                                cursor,
                                dpi,
                            );
                            None
                        } else {
                            // 经过外部应用窗口边缘时给予 150ms 宽限，避免斜线拖跨窗口误触发系统 OLE 拖拽
                            let now = Instant::now();
                            let since = *app.boxes[bx_idx].cross_drag_ext_since.get_or_insert(now);
                            if now.saturating_duration_since(since).as_millis() < 150 {
                                app.drag_ghost.show_at(
                                    &app.gpu,
                                    &mut app.icons,
                                    &target,
                                    &name,
                                    total_count,
                                    cursor,
                                    dpi,
                                );
                                return None;
                            }
                            app.drag_ghost.hide();
                            app.clear_all_box_drop_indicators();
                            let handed = app.boxes[bx_idx].finish_cross_drag(
                                &app.gpu,
                                &mut app.icons,
                                &app.config.boxes[cfg_idx],
                            );
                            app.clear_all_selections_except(None);
                            if handed.is_empty() {
                                None
                            } else {
                                Some((handed, ignore))
                            }
                        }
                    }
                }
            })
            .flatten();

            if let Some((handed_items, ignore_hwnds)) = external_ole_drag {
                let first_src = handed_items
                    .first()
                    .map(|(sid, _)| sid.clone())
                    .filter(|s| !s.is_empty());
                let source_pairs: Vec<(String, String)> = handed_items
                    .iter()
                    .filter(|(sid, _)| !sid.is_empty())
                    .map(|(sid, p)| (sid.clone(), normalize_path(p)))
                    .collect();
                let paths: Vec<String> = handed_items.iter().map(|(_, p)| p.clone()).collect();
                ACTIVE_DRAG_SOURCE_BOX.with(|s| *s.borrow_mut() = first_src);
                ACTIVE_DRAG_SOURCE_PAIRS.with(|s| *s.borrow_mut() = source_pairs);
                let outcome = start_system_file_drag_many_ignoring(&paths, &ignore_hwnds);
                ACTIVE_DRAG_SOURCE_BOX.with(|s| *s.borrow_mut() = None);
                ACTIVE_DRAG_SOURCE_PAIRS.with(|s| s.borrow_mut().clear());

                if !outcome.escaped && outcome.effect.0 == 0 && outcome.over_desktop_wallpaper {
                    let wp_items: Vec<(Option<String>, String)> = handed_items
                        .into_iter()
                        .filter(|(_, p)| Path::new(p).exists())
                        .map(|(sid, p)| ((!sid.is_empty()).then_some(sid), p))
                        .collect();
                    crate::place_files_as_free_icons(wp_items, outcome.drop_point);
                } else {
                    crate::with_app_mut(|app| {
                        crate::organizer::prune_missing_desktop_group_items(&mut app.config);
                        app.refresh_all_boxes();
                    });
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::with_app_mut(|app| {
                app.clear_header_tooltip();
                if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                    let cfg = &app.config.boxes[cfg_idx];
                    app.boxes[bx_idx].on_mouse_leave(&app.gpu, &mut app.icons, cfg);
                }
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            crate::with_app_mut(|app| {
                if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                    let cfg = &app.config.boxes[cfg_idx];
                    app.boxes[bx_idx].on_wheel(&app.gpu, &mut app.icons, delta, cfg);
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                crate::with_app_mut(|app| {
                    app.guides.hide();
                    app.drag_ghost.hide();
                    app.clear_all_box_drop_indicators();
                    if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                        if app.boxes[bx_idx].is_dragging() {
                            let _ = app.boxes[bx_idx].on_left_up(
                                &app.gpu,
                                &mut app.icons,
                                &mut app.config.boxes[cfg_idx],
                                false,
                            );
                        } else {
                            app.boxes[bx_idx].clear_selection(
                                &app.gpu,
                                &mut app.icons,
                                &app.config.boxes[cfg_idx],
                            );
                        }
                    }
                    app.sync_selection_watch();
                });
                return LRESULT(0);
            }
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            if ctrl && !shift && vk == 0x41 {
                // Ctrl+A 全选当前格子（折叠态禁用）
                crate::with_app_mut(|app| {
                    if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                        if !app.config.boxes[cfg_idx].collapsed
                            && app.boxes[bx_idx].select_all(
                                &app.gpu,
                                &mut app.icons,
                                &app.config.boxes[cfg_idx],
                            )
                        {
                            app.note_selection_activity_mode(hwnd, true);
                        }
                    }
                });
                return LRESULT(0);
            }
            let ctx = crate::with_app_mut(|app| {
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let bcfg = &app.config.boxes[cfg_idx];
                if bcfg.collapsed {
                    return None;
                }
                let sel = app.boxes[bx_idx].selected_entry();
                let all_items: Vec<(Option<String>, String)> = app
                    .collect_all_selected_items()
                    .into_iter()
                    .map(|(sid, e)| (sid, e.target))
                    .collect();
                let all_paths: Vec<String> = app.collect_all_selected_paths();
                let tdir = DesktopBoxWindow::target_dir_for_ops(bcfg);
                Some((bcfg.id.clone(), bcfg.mode, sel, all_items, all_paths, tdir))
            })
            .flatten();

            if let Some((box_id, box_mode, sel, all_items, all_paths, target_dir)) = ctx {
                let is_single_rb = all_items.len() == 1
                    && crate::config::is_recycle_bin_target(&all_items[0].1);
                if is_single_rb {
                    if !ctrl && !shift && vk == VK_RETURN.0 {
                        shell_open(&all_items[0].1, "");
                    }
                    return LRESULT(0);
                }
                let all_items: Vec<(Option<String>, String)> = all_items
                    .into_iter()
                    .filter(|(_, p)| !crate::config::is_recycle_bin_target(p))
                    .collect();
                let all_paths: Vec<String> = all_paths
                    .into_iter()
                    .filter(|p| !crate::config::is_recycle_bin_target(p))
                    .collect();
                match (ctrl, shift, vk) {
                    (true, true, 0x43) => {
                        if !all_paths.is_empty() {
                            let _ = clipboard_set_quoted_paths(hwnd, &all_paths);
                            crate::with_app_mut(|app| app.touch_selection_activity());
                        }
                    }
                    (true, false, 0x43) => {
                        if !all_paths.is_empty() {
                            let _ = clipboard_set_files(hwnd, &all_paths, false);
                            crate::with_app_mut(|app| app.touch_selection_activity());
                        }
                    }
                    (true, false, 0x58) => {
                        if !all_paths.is_empty() {
                            let _ = clipboard_set_files(hwnd, &all_paths, true);
                            crate::with_app_mut(|app| app.touch_selection_activity());
                        }
                    }
                    (true, false, 0x56) => {
                        if let Some(dir) = target_dir {
                            paste_into_box(hwnd, &box_id, box_mode, &dir);
                        }
                    }
                    (false, false, v) if v == VK_F2.0 && all_items.len() == 1 => {
                        if let Some(entry) = sel {
                            start_inline_rename_in_box(hwnd, &entry.target);
                        }
                    }
                    (false, _, v) if v == VK_DELETE.0 => {
                        if !all_items.is_empty() {
                            let shortcut_ids = crate::shortcut_box_ids_snapshot();
                            crate::execute_delete_selected_items(hwnd, all_items, &shortcut_ids);
                        }
                    }
                    (false, false, v) if v == VK_RETURN.0 && !all_paths.is_empty() => {
                        crate::with_app_mut(|app| app.clear_all_selections_except(None));
                        crate::execute_open_items(hwnd, &all_paths);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_lparam_xy(lparam);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            // 点在内容区时在 with_app_mut 之前激活窗口，避免重入 WM_ACTIVATE 触发 RefCell 借用冲突
            let hh = scale_f32(HEADER_HEIGHT_DIP, get_window_dpi(hwnd));
            if y > hh {
                activate_desktop_window(hwnd);
            }
            let pending = crate::with_app_mut(|app| {
                app.clear_header_tooltip();
                if !ctrl {
                    app.clear_all_selections_except(Some(hwnd));
                }
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let (action, changed) = app.boxes[bx_idx].on_left_down(
                    &app.gpu,
                    &mut app.icons,
                    x,
                    y,
                    &mut app.config.boxes[cfg_idx],
                    ctrl,
                    shift,
                );
                if changed {
                    app.mark_config_dirty();
                }
                if app.boxes[bx_idx].has_selection() {
                    app.note_selection_activity_mode(hwnd, ctrl);
                } else if ctrl {
                    app.remove_selection_owner(hwnd);
                } else {
                    app.sync_selection_watch();
                }
                match action {
                    BoxLeftDownAction::OpenMenu { anchor_pt } => Some((
                        Some(build_menu_snapshot(app, bx_idx, cfg_idx, None, Some(anchor_pt))),
                        None,
                    )),
                    BoxLeftDownAction::OpenNewItemMenu {
                        target_dir,
                        screen_pt,
                    } => {
                        let id = app.config.boxes[cfg_idx].id.clone();
                        Some((None, Some((id, target_dir, screen_pt))))
                    }
                    BoxLeftDownAction::None => None,
                }
            })
            .flatten();

            if let Some((menu_snap, new_item_req)) = pending {
                if let Some(snap) = menu_snap {
                    run_box_context_menu(hwnd, snap);
                } else if let Some((id, dir, pt)) = new_item_req {
                    run_new_item_popup_menu(hwnd, &id, &dir, pt);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let cross_drop = crate::with_app_mut(|app| {
                app.guides.hide();
                app.drag_ghost.hide();
                app.clear_all_box_drop_indicators();
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                if app.boxes[bx_idx].is_cross_dragging() {
                    let items = app.boxes[bx_idx].finish_cross_drag(
                        &app.gpu,
                        &mut app.icons,
                        &app.config.boxes[cfg_idx],
                    );
                    if items.is_empty() {
                        app.sync_selection_watch();
                        return Some(CrossDropTarget::None);
                    }
                    app.clear_all_selections_except(None);
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);

                    if app.boxes_visible {
                        for (i, ob) in app.boxes.iter().enumerate() {
                            if i == bx_idx {
                                continue;
                            }
                            let mut r = RECT::default();
                            if GetWindowRect(ob.hwnd, &mut r).is_ok()
                                && cur.x >= r.left
                                && cur.x <= r.right
                                && cur.y >= r.top
                                && cur.y <= r.bottom
                            {
                                return Some(CrossDropTarget::Box {
                                    target_hwnd: ob.hwnd,
                                    items,
                                    drop_pt: cur,
                                });
                            }
                        }
                    }

                    if app.dock.is_visible() {
                        let mut dr = RECT::default();
                        if GetWindowRect(app.dock.hwnd, &mut dr).is_ok()
                            && cur.x >= dr.left
                            && cur.x <= dr.right
                            && cur.y >= dr.top
                            && cur.y <= dr.bottom
                        {
                            let paths: Vec<String> = items
                                .into_iter()
                                .map(|(_, p)| p)
                                .filter(|p| !crate::config::is_recycle_bin_target(p))
                                .collect();
                            if !paths.is_empty() {
                                return Some(CrossDropTarget::Dock { paths });
                            }
                            return Some(CrossDropTarget::None);
                        }
                    }

                    let ignore = app.wallpaper_ignore_hwnds(&[]);
                    if is_point_over_desktop_wallpaper_ignoring(cur, &ignore) {
                        let wp_items: Vec<(Option<String>, String)> = items
                            .into_iter()
                            .filter(|(_, p)| {
                                crate::config::is_recycle_bin_target(p) || Path::new(p).exists()
                            })
                            .map(|(sid, p)| ((!sid.is_empty()).then_some(sid), p))
                            .collect();
                        if !wp_items.is_empty() {
                            return Some(CrossDropTarget::DesktopWallpaper {
                                items: wp_items,
                                drop_pt: cur,
                            });
                        }
                    }
                    app.schedule_idle_trim();
                    return Some(CrossDropTarget::None);
                }

                if app.boxes[bx_idx].on_left_up(
                    &app.gpu,
                    &mut app.icons,
                    &mut app.config.boxes[cfg_idx],
                    true,
                ) {
                    app.mark_config_dirty();
                    app.schedule_idle_trim();
                }
                if app.boxes[bx_idx].has_selection() {
                    app.note_selection_activity_mode(hwnd, true);
                } else {
                    app.remove_selection_owner(hwnd);
                }
                Some(CrossDropTarget::None)
            })
            .flatten();

            if let Some(action) = cross_drop {
                match action {
                    CrossDropTarget::Box {
                        target_hwnd,
                        items,
                        drop_pt,
                    } => {
                        let paths: Vec<String> = items.iter().map(|(_, p)| p.clone()).collect();
                        let source_pairs: Vec<(String, String)> = items
                            .iter()
                            .filter(|(sid, _)| !sid.is_empty())
                            .map(|(sid, p)| (sid.clone(), normalize_path(p)))
                            .collect();
                        handle_drop_into_box_at(
                            target_hwnd,
                            paths,
                            Some(drop_pt),
                            None,
                            source_pairs,
                        );
                    }
                    CrossDropTarget::Dock { paths } => {
                        crate::with_app_mut(|app| app.pin_files_to_dock(&paths));
                    }
                    CrossDropTarget::DesktopWallpaper { items, drop_pt } => {
                        crate::place_files_as_free_icons(items, drop_pt);
                    }
                    CrossDropTarget::None => {}
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            crate::with_app_mut(|app| {
                app.guides.hide();
                app.drag_ghost.hide();
                app.clear_all_box_drop_indicators();
                if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                    if app.boxes[bx_idx].on_left_up(
                        &app.gpu,
                        &mut app.icons,
                        &mut app.config.boxes[cfg_idx],
                        false,
                    ) {
                        app.mark_config_dirty();
                    }
                }
                app.sync_selection_watch();
            });
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = unpack_lparam_xy(lparam);
            let action = crate::with_app_mut(|app| {
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let (act, changed) = app.boxes[bx_idx].on_left_dblclick(
                    &app.gpu,
                    &mut app.icons,
                    x,
                    y,
                    &mut app.config.boxes[cfg_idx],
                );
                if changed {
                    app.mark_config_dirty();
                }
                app.sync_selection_watch();
                Some(act)
            })
            .flatten();

            if let Some(act) = action {
                match act {
                    BoxDblClickAction::OpenTarget(t) => shell_open(&t, ""),
                    BoxDblClickAction::InlineRenameTitle {
                        box_id,
                        cur_title,
                        screen_rect,
                    } => {
                        if let Some(new_title) =
                            run_inline_text_edit(hwnd, screen_rect, &cur_title, -1, false, 13, true)
                        {
                            let trimmed = new_title.trim().to_string();
                            if trimmed != cur_title {
                                crate::mutate_box(&box_id, |bcfg| {
                                    bcfg.title = trimmed;
                                });
                            }
                        }
                    }
                    BoxDblClickAction::None => {}
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = unpack_lparam_xy(lparam);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let snap = crate::with_app_mut(|app| {
                app.clear_header_tooltip();
                let (bx_idx, cfg_idx) = app.find_box_and_config_indices(hwnd)?;
                let (hit, keep_existing) = {
                    let bcfg = &app.config.boxes[cfg_idx];
                    let hit = app.boxes[bx_idx].hit_entry_at(x, y, bcfg.collapsed);
                    let already_sel = hit
                        .as_ref()
                        .is_some_and(|(_, e)| app.boxes[bx_idx].is_target_selected(&e.norm_target));
                    (hit, already_sel || ctrl)
                };
                if !keep_existing {
                    app.clear_all_selections_except(Some(hwnd));
                }
                let bcfg = &app.config.boxes[cfg_idx];
                match hit.as_ref() {
                    Some((_, e)) => {
                        if keep_existing {
                            if !app.boxes[bx_idx].is_target_selected(&e.norm_target) {
                                app.boxes[bx_idx]
                                    .selected_targets
                                    .insert(e.norm_target.clone());
                                app.boxes[bx_idx].primary_selected = Some(e.norm_target.clone());
                                app.boxes[bx_idx].render(&app.gpu, &mut app.icons, bcfg);
                            }
                        } else {
                            app.boxes[bx_idx].set_single_selection(e.norm_target.clone());
                            app.boxes[bx_idx].render(&app.gpu, &mut app.icons, bcfg);
                        }
                    }
                    None => {
                        if !ctrl {
                            app.boxes[bx_idx].clear_selection(&app.gpu, &mut app.icons, bcfg);
                        }
                    }
                }
                let did_pause = if app.boxes[bx_idx].has_selection() {
                    app.note_selection_activity_mode(hwnd, keep_existing);
                    app.pause_selection_watch();
                    true
                } else {
                    app.sync_selection_watch();
                    false
                };
                Some((build_menu_snapshot(app, bx_idx, cfg_idx, hit, None), did_pause))
            })
            .flatten();
            if let Some((s, did_pause)) = snap {
                let had_hit = s.hit_entry.is_some();
                run_box_context_menu(hwnd, s);
                if did_pause {
                    crate::with_app_mut(|app| app.resume_selection_watch(had_hit));
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_BOX_AUTOSCROLL {
                crate::with_app_mut(|app| {
                    if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                        let cfg = &app.config.boxes[cfg_idx];
                        app.boxes[bx_idx].on_auto_scroll_tick(&app.gpu, &mut app.icons, cfg);
                    }
                });
            }
            LRESULT(0)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut c_void);
            let files = extract_dropped_files(hdrop);
            DragFinish(hdrop);
            let mut drop_pt = POINT::default();
            let pt_opt = GetCursorPos(&mut drop_pt).ok().map(|_| drop_pt);
            let source_pairs = ACTIVE_DRAG_SOURCE_PAIRS.with(|s| s.borrow().clone());
            handle_drop_into_box_at(hwnd, files, pt_opt, None, source_pairs);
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
                if let Some((bx_idx, cfg_idx)) = app.find_box_and_config_indices(hwnd) {
                    app.boxes[bx_idx].on_dpi_change(
                        &app.gpu,
                        &mut app.icons,
                        &app.config.boxes[cfg_idx],
                    );
                }
            });
            LRESULT(0)
        }
        WM_PAINT => handle_empty_paint(hwnd),
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_BOX_AUTOSCROLL);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    })
}
