use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::app_msg::{WM_APP_ASYNC_DROP_DONE, WM_APP_ASYNC_PASTE_DONE};
use crate::config::{AppConfig, BoxMode, ShortcutEntry, SortBy};
use crate::organizer::{desktop_dirs, is_in_desktop_dirs};
use crate::shell_ops::{
    clear_clipboard, clipboard_get_files, copy_or_move_files_batch, copy_or_move_files_into,
    create_exclusive_file, create_from_template, discover_new_item_templates, NewItemTemplate,
};
use crate::ui::menu::PopupMenuBuilder;
use crate::ui::text_input::{
    inline_rename_selection_utf16_end, prompt_text_dialog, run_inline_text_edit,
};
use crate::util::{display_name_for_entry, normalize_path, validate_windows_filename};
use crate::win32::{
    info_dialog, move_file_cross_volume_no_overwrite, move_file_no_overwrite, unique_dest_path,
};

use super::model::{
    collect_tracked_virtual_norms, insert_manual_order_at, insert_shortcut_entries_at,
    plan_box_paste, rewrite_config_paths_after_rename, BoxEntry, PastePlan,
};
use super::ACTIVE_DRAG_SOURCE_BOX;

/// 后台异步拖入/复制任务回传主线程的结果载荷
pub struct AsyncDropResult {
    pub box_id: String,
    pub landed_norms: Vec<String>,
    /// 仅包含真实移动成功的源文件（复制及移动失败回退复制绝不包含）
    pub moved_src_norms: Vec<String>,
    /// 仅包含已真实移动成功的源快捷入口 `(box_id, norm_path)`
    pub shortcut_removals: Vec<(String, String)>,
    pub fallback_copied_count: usize,
    pub failed_count: usize,
    pub precise_insert_idx: Option<usize>,
}

/// 后台异步粘贴任务回传主线程的结果载荷（防止大文件 Ctrl+V 冻结 UI 线程）
pub struct AsyncPasteResult {
    pub box_id: String,
    pub box_mode: BoxMode,
    pub created: Vec<String>,
    pub virtual_moved: Vec<String>,
    pub failed_count: usize,
    pub is_cut: bool,
    pub clear_clipboard_hwnd_raw: usize,
}

/// 纯逻辑：筛选可从源快捷格安全移除的条目（仅对真实成功目标集合生效，且不从目标格自身移除）
fn filter_confirmed_shortcut_removals(
    sources: &[(String, String)],
    committed_norms: &[String],
    dest_box_id: &str,
) -> Vec<(String, String)> {
    sources
        .iter()
        .filter(|(sid, norm)| sid != dest_box_id && committed_norms.contains(norm))
        .cloned()
        .collect()
}

/// 将已成功落入目标格子的项目从源 `Shortcuts` / `DesktopGroup` 格子移出；
/// 按住 Ctrl（`copy_only == true`）时保留非回收站源条目以实现复制。
fn apply_move_removals_to_boxes(
    cfg: &mut AppConfig,
    source_pairs: &[(String, String)],
    committed_norms: &[String],
    dest_box_id: &str,
    copy_only: bool,
) -> bool {
    if source_pairs.is_empty() || committed_norms.is_empty() {
        return false;
    }
    let pairs = filter_confirmed_shortcut_removals(source_pairs, committed_norms, dest_box_id);
    let mut removed = false;
    for (sid, norm) in pairs {
        let is_rb = crate::config::is_recycle_bin_target(&norm);
        if copy_only && !is_rb {
            continue;
        }
        if let Some(bcfg) = cfg.boxes.iter_mut().find(|b| b.id == sid) {
            if matches!(bcfg.mode, BoxMode::Shortcuts | BoxMode::DesktopGroup) {
                let before = bcfg.items.len();
                bcfg.items.retain(|it| normalize_path(&it.target) != norm);
                if bcfg.items.len() != before {
                    removed = true;
                }
            }
        }
    }
    removed
}

pub fn run_new_item_popup_menu(owner: HWND, box_id: &str, target_dir: &str, screen_pt: POINT) {
    let templates = discover_new_item_templates();
    if templates.is_empty() {
        return;
    }
    let Some(mut menu) = PopupMenuBuilder::new() else {
        return;
    };
    for (i, tpl) in templates.iter().enumerate() {
        menu.item(i + 1, &tpl.label);
        if i == 0 {
            menu.separator();
        }
    }
    let cmd = menu.track(owner, screen_pt, false);
    if cmd >= 1 && cmd <= templates.len() {
        create_new_item_with_template(owner, box_id, target_dir, &templates[cmd - 1]);
    }
}

pub fn create_new_item_with_template(
    owner: HWND,
    box_id: &str,
    target_dir: &str,
    tpl: &NewItemTemplate,
) {
    if !Path::new(target_dir).is_dir() {
        info_dialog(
            owner,
            "无法新建",
            &format!(
                "目标文件夹不存在（可能已被重命名、移动或删除）：\n{}\n\n未重建旧目录，可在格子右键重新指定文件夹。",
                target_dir
            ),
        );
        return;
    }

    match create_from_template(Path::new(target_dir), tpl, &tpl.default_name) {
        Ok(created_path) => {
            let path_str = created_path.to_string_lossy().to_string();
            let display_name =
                display_name_for_entry(&created_path, created_path.is_dir(), &tpl.default_name);

            let target_box_hwnd = crate::with_app_mut(|app| {
                app.record_known_desktop_path(&created_path);
                if let Some(bcfg) = app.config.boxes.iter_mut().find(|b| b.id == box_id) {
                    if bcfg.mode == BoxMode::DesktopGroup {
                        bcfg.items.push(ShortcutEntry {
                            name: display_name,
                            target: path_str.clone(),
                        });
                        let _ = app.save_config_now();
                    }
                }
                app.refresh_all_boxes();
                app.boxes
                    .iter()
                    .find(|b| b.id == box_id)
                    .map(|b| b.hwnd)
                    .unwrap_or(owner)
            })
            .unwrap_or(owner);

            start_inline_rename_in_box(target_box_hwnd, &path_str);
        }
        Err(e) => info_dialog(owner, "新建失败", &e),
    }
}

pub fn start_inline_rename_in_box(box_hwnd: HWND, target_path: &str) {
    let target_norm = normalize_path(target_path);
    let prepared = crate::with_app_mut(|app| {
        app.clear_all_selections_except(Some(box_hwnd));
        let (bx_idx, cfg_idx) = app.find_box_and_config_indices(box_hwnd)?;
        let was_collapsed = app.config.boxes[cfg_idx].collapsed;
        let res = app.boxes[bx_idx].prepare_inline_rename_rect(
            &app.gpu,
            &mut app.icons,
            &mut app.config.boxes[cfg_idx],
            &target_norm,
        )?;
        if was_collapsed && !app.config.boxes[cfg_idx].collapsed {
            let _ = app.save_config_now();
        }
        app.note_selection_activity(box_hwnd);
        app.pause_selection_watch();
        Some(res)
    })
    .flatten();

    if let Some((entry, rect, center_align)) = prepared {
        rename_disk_entry_inline(box_hwnd, &entry, Some(rect), center_align);
        crate::with_app_mut(|app| app.resume_selection_watch(true));
    }
}

pub fn rename_disk_entry_inline(
    owner: HWND,
    entry: &BoxEntry,
    screen_rect: Option<RECT>,
    center_align: bool,
) {
    let old_path = PathBuf::from(&entry.target);
    let Some(parent) = old_path.parent() else {
        return;
    };
    let current_full_name = old_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&entry.name);
    let is_dir = old_path.is_dir();

    let mut draft = current_full_name.to_string();
    let new_path = loop {
        let new_name = if let Some(rect) = screen_rect {
            let sel_end = inline_rename_selection_utf16_end(&draft, is_dir);
            run_inline_text_edit(owner, rect, &draft, sel_end, center_align, 12, false)
        } else {
            prompt_text_dialog(
                owner,
                "重命名",
                "请输入新的名称（回车确认）：",
                &draft,
            )
        };
        let Some(new_name) = new_name else {
            return;
        };
        if new_name.trim().is_empty() {
            return;
        }

        let clean = match validate_windows_filename(&new_name) {
            Ok(v) => v,
            Err(msg) => {
                info_dialog(owner, "重命名失败", msg);
                draft = new_name;
                continue;
            }
        };
        if clean == current_full_name {
            return;
        }

        let candidate = parent.join(&clean);
        // 直接调用原子不覆盖 move_file_no_overwrite，消除 exists() -> rename() 的 TOCTOU 竞态
        if let Err(e) = move_file_no_overwrite(&old_path, &candidate) {
            info_dialog(
                owner,
                "重命名失败",
                &format!("无法重命名（可能已存在同名项或被占用）：\n{}", e),
            );
            draft = clean;
            continue;
        }
        break candidate;
    };

    let renamed_is_dir = new_path.is_dir();
    let save_err = crate::with_app_mut(|app| {
        rewrite_config_paths_after_rename(&mut app.config, &old_path, &new_path, renamed_is_dir);
        let res = app.save_config_now();
        app.refresh_all_boxes();
        app.refresh_dock_windows();
        res.err()
    })
    .flatten();
    if let Some(err) = save_err {
        info_dialog(
            owner,
            "重命名成功，但配置暂未保存",
            &format!(
                "磁盘文件已重命名成功，但配置文件写入失败：\n{}\n\n程序将自动重试写入，退出前若仍未保存也会再次提醒。",
                err
            ),
        );
    }
}

pub fn paste_into_box(owner: HWND, box_id: &str, box_mode: BoxMode, target_dir: &str) {
    if box_mode == BoxMode::Folder && !Path::new(target_dir).is_dir() {
        info_dialog(
            owner,
            "粘贴失败",
            &format!(
                "目标映射文件夹不存在（可能已被重命名、移动或删除）：\n{}\n\n未移动任何文件，也未重新创建旧目录。",
                target_dir
            ),
        );
        return;
    }

    let (sources, is_cut) = clipboard_get_files();
    if sources.is_empty() {
        return;
    }
    let dirs = desktop_dirs();
    let (tracked_virtual_norms, coord_hwnd) = crate::with_app_mut(|app| {
        (collect_tracked_virtual_norms(&app.config), app.coord_hwnd)
    })
    .unwrap_or_else(|| (std::collections::HashSet::new(), owner));

    match plan_box_paste(box_mode, &sources, is_cut, &dirs, &tracked_virtual_norms) {
        PastePlan::VirtualDesktopMove {
            virtual_desktop_sources,
            external_sources,
        } => {
            if external_sources.is_empty() {
                let all_paths: Vec<String> = virtual_desktop_sources
                    .into_iter()
                    .filter(|p| Path::new(p).exists())
                    .collect();
                if all_paths.is_empty() {
                    return;
                }
                crate::with_app_mut(|app| {
                    let Some(cfg_idx) = app.config.boxes.iter().position(|b| b.id == box_id) else {
                        return;
                    };
                    for p_str in &all_paths {
                        let norm = normalize_path(p_str);
                        app.config
                            .free_icons
                            .retain(|fi| normalize_path(&fi.target) != norm);
                        for (bi, b) in app.config.boxes.iter_mut().enumerate() {
                            if bi != cfg_idx && b.mode == BoxMode::DesktopGroup {
                                b.items.retain(|it| normalize_path(&it.target) != norm);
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
                            }
                        }
                    }
                    let _ = app.save_config_now();
                    app.refresh_all_boxes();
                });
                clear_clipboard(owner);
                return;
            }

            let box_id = box_id.to_string();
            let dest_dir = PathBuf::from(target_dir);
            let coord_raw = coord_hwnd.0 as usize;
            let owner_raw = owner.0 as usize;
            thread::spawn(move || {
                let res =
                    copy_or_move_files_batch(HWND::default(), &external_sources, &dest_dir, true);
                let virtual_moved: Vec<String> = virtual_desktop_sources
                    .into_iter()
                    .filter(|p| Path::new(p).exists())
                    .collect();
                let payload = Box::new(AsyncPasteResult {
                    box_id,
                    box_mode,
                    created: res.created,
                    virtual_moved,
                    failed_count: res.failed_count,
                    is_cut: true,
                    clear_clipboard_hwnd_raw: owner_raw,
                });
                let ptr = Box::into_raw(payload);
                unsafe {
                    if PostMessageW(
                        HWND(coord_raw as *mut std::ffi::c_void),
                        WM_APP_ASYNC_PASTE_DONE,
                        WPARAM(ptr as usize),
                        LPARAM(0),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(ptr));
                    }
                }
            });
        }
        PastePlan::DiskCopyOrMove { sources, is_cut } => {
            let box_id = box_id.to_string();
            let dest_dir = PathBuf::from(target_dir);
            let coord_raw = coord_hwnd.0 as usize;
            let owner_raw = owner.0 as usize;
            thread::spawn(move || {
                let res = copy_or_move_files_batch(HWND::default(), &sources, &dest_dir, is_cut);
                let payload = Box::new(AsyncPasteResult {
                    box_id,
                    box_mode,
                    created: res.created,
                    virtual_moved: Vec::new(),
                    failed_count: res.failed_count,
                    is_cut,
                    clear_clipboard_hwnd_raw: owner_raw,
                });
                let ptr = Box::into_raw(payload);
                unsafe {
                    if PostMessageW(
                        HWND(coord_raw as *mut std::ffi::c_void),
                        WM_APP_ASYNC_PASTE_DONE,
                        WPARAM(ptr as usize),
                        LPARAM(0),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(ptr));
                    }
                }
            });
        }
    }
}

pub fn handle_drop_into_box_at(
    target_hwnd: HWND,
    files: Vec<String>,
    drop_screen_pt: Option<POINT>,
    explicit_source_box_id: Option<String>,
    move_shortcut_sources: Vec<(String, String)>,
) {
    if files.is_empty() {
        return;
    }
    let copy_only = unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 };
    let source_box_id =
        explicit_source_box_id.or_else(|| ACTIVE_DRAG_SOURCE_BOX.with(|s| s.borrow().clone()));

    struct FolderJob {
        coord_hwnd: HWND,
        box_id: String,
        folder: String,
        files: Vec<String>,
        precise_insert_idx: Option<usize>,
        copy_only: bool,
        move_shortcut_sources: Vec<(String, String)>,
    }

    let mut spawn_folder_job: Option<FolderJob> = None;
    let mut info_notice: Option<(&'static str, String)> = None;

    let missing_folder_err = crate::with_app_mut(|app| -> Option<String> {
        let (bx_idx, cfg_idx) = app.find_box_and_config_indices(target_hwnd)?;
        let target_id = app.config.boxes[cfg_idx].id.clone();
        if source_box_id.as_deref() == Some(target_id.as_str()) {
            return None;
        }

        let target_collapsed = app.config.boxes[cfg_idx].collapsed;
        let is_manual_sort = app.config.boxes[cfg_idx].sort_by == SortBy::Manual;
        // 仅当目标格子当前处于手动排序模式时使用精确落点插槽，绝不覆盖用户的自动排序设置
        let precise_insert_idx = if !target_collapsed && is_manual_sort {
            drop_screen_pt.map(|pt| {
                app.boxes[bx_idx]
                    .compute_drop_insert_slot(pt, &app.config.boxes[cfg_idx])
                    .insert_idx
            })
        } else {
            None
        };

        let remove_free_for = |cfg: &mut AppConfig, committed_norms: &[String]| -> bool {
            if committed_norms.is_empty() {
                return false;
            }
            let before = cfg.free_icons.len();
            cfg.free_icons.retain(|fi| {
                let norm = normalize_path(&fi.target);
                let is_rb = crate::config::is_recycle_bin_target(&fi.target);
                if copy_only && !is_rb {
                    true
                } else {
                    !committed_norms.contains(&norm)
                }
            });
            cfg.free_icons.len() != before
        };

        let remove_shortcuts_for = |cfg: &mut AppConfig, committed_norms: &[String]| -> bool {
            apply_move_removals_to_boxes(
                cfg,
                &move_shortcut_sources,
                committed_norms,
                &target_id,
                copy_only,
            )
        };

        let remove_recycle_bin_from_other_boxes = |cfg: &mut AppConfig, keep_idx: usize| -> bool {
            let mut removed = false;
            for (bi, b) in cfg.boxes.iter_mut().enumerate() {
                if bi == keep_idx {
                    continue;
                }
                if matches!(b.mode, BoxMode::DesktopGroup | BoxMode::Shortcuts) {
                    let before = b.items.len();
                    b.items
                        .retain(|it| !crate::config::is_recycle_bin_target(&it.target));
                    if b.items.len() != before {
                        removed = true;
                    }
                }
            }
            removed
        };

        match app.config.boxes[cfg_idx].mode {
            BoxMode::DesktopGroup => {
                if precise_insert_idx.is_some() {
                    app.boxes[bx_idx]
                        .freeze_current_order_as_manual(&mut app.config.boxes[cfg_idx]);
                }
                let mut new_entries = Vec::with_capacity(files.len());
                let mut committed_norms = Vec::with_capacity(files.len());
                let mut includes_rb = false;
                for f in &files {
                    let is_rb = crate::config::is_recycle_bin_target(f);
                    let p = Path::new(f);
                    if !is_rb && !p.exists() {
                        continue;
                    }
                    let norm = normalize_path(f);
                    if is_rb {
                        includes_rb = true;
                    }
                    for (bi, b) in app.config.boxes.iter_mut().enumerate() {
                        if bi != cfg_idx && b.mode == BoxMode::DesktopGroup {
                            b.items.retain(|it| normalize_path(&it.target) != norm);
                        }
                    }
                    new_entries.push(ShortcutEntry {
                        name: if is_rb {
                            "回收站".to_string()
                        } else {
                            display_name_for_entry(p, p.is_dir(), f)
                        },
                        target: f.clone(),
                    });
                    committed_norms.push(norm);
                }
                if new_entries.is_empty() {
                    return None;
                }
                if includes_rb {
                    remove_recycle_bin_from_other_boxes(&mut app.config, cfg_idx);
                }

                let target_box = &mut app.config.boxes[cfg_idx];
                if let Some(ins_idx) = precise_insert_idx {
                    insert_shortcut_entries_at(&mut target_box.items, new_entries, ins_idx);
                } else {
                    for entry in new_entries {
                        let norm = normalize_path(&entry.target);
                        if !target_box
                            .items
                            .iter()
                            .any(|it| normalize_path(&it.target) == norm)
                        {
                            target_box.items.push(entry);
                        }
                    }
                }
                remove_free_for(&mut app.config, &committed_norms);
                remove_shortcuts_for(&mut app.config, &committed_norms);
                let _ = app.save_config_now();
                app.refresh_all_boxes();
            }
            BoxMode::DesktopInbox => {
                if copy_only {
                    info_notice = Some((
                        "桌面未分类不支持复制",
                        "「桌面未分类」是未归属桌面文件的实时视图，仅支持移入，不支持按住 Ctrl 复制。\n松开 Ctrl 再次拖入即可将桌面文件归入未分类。"
                            .to_string(),
                    ));
                    return None;
                }
                let total_files = files.len();
                let desktop_files: Vec<String> = files
                    .into_iter()
                    .filter(|f| {
                        let p = Path::new(f);
                        !crate::config::is_recycle_bin_target(f)
                            && p.exists()
                            && is_in_desktop_dirs(p)
                    })
                    .collect();
                let skipped = total_files.saturating_sub(desktop_files.len());
                if desktop_files.is_empty() {
                    info_notice = Some((
                        "无法移入桌面未分类",
                        "「桌面未分类」仅接收真实位于桌面目录下的文件（回收站等虚拟项目请拖入普通桌面分组或纯快捷格子）。\n原项目已完整保留。"
                            .to_string(),
                    ));
                    return None;
                }
                if precise_insert_idx.is_some() {
                    app.boxes[bx_idx]
                        .freeze_current_order_as_manual(&mut app.config.boxes[cfg_idx]);
                }
                let mut new_norms = Vec::with_capacity(desktop_files.len());
                for f in &desktop_files {
                    let norm = normalize_path(f);
                    for b in &mut app.config.boxes {
                        if b.mode == BoxMode::DesktopGroup {
                            b.items.retain(|it| normalize_path(&it.target) != norm);
                        }
                    }
                    new_norms.push(norm);
                }
                if let Some(ins_idx) = precise_insert_idx {
                    insert_manual_order_at(
                        &mut app.config.boxes[cfg_idx].manual_order,
                        new_norms.clone(),
                        ins_idx,
                    );
                }
                remove_free_for(&mut app.config, &new_norms);
                remove_shortcuts_for(&mut app.config, &new_norms);
                let _ = app.save_config_now();
                app.refresh_all_boxes();
                if skipped > 0 {
                    // 按最终归属统计真正位于未分类（已脱离任何分组与自由图标）的项目数
                    let inbox_norms: std::collections::HashSet<String> =
                        crate::organizer::list_unassigned_desktop_entries(&app.config)
                            .into_iter()
                            .map(|e| normalize_path(&e.target))
                            .collect();
                    let moved_in = new_norms
                        .iter()
                        .filter(|n| inbox_norms.contains(n.as_str()))
                        .count();
                    info_notice = Some((
                        "部分项目已跳过",
                        format!(
                            "已将 {} 项桌面文件移入「桌面未分类」。\n另有 {} 项不是桌面文件或不存在，已保留原入口。",
                            moved_in, skipped
                        ),
                    ));
                }
            }
            BoxMode::Folder => {
                let real_files: Vec<String> = files
                    .into_iter()
                    .filter(|f| !crate::config::is_recycle_bin_target(f))
                    .collect();
                if real_files.is_empty() {
                    info_notice = Some((
                        "无法移入文件夹格子",
                        "回收站是系统虚拟项目，不能移入普通磁盘文件夹格子。\n请将它拖入「桌面分组」格子、「纯快捷」格子或留在桌面空白处。"
                            .to_string(),
                    ));
                    return None;
                }
                if let Some(folder) = app.config.boxes[cfg_idx].folder_path.clone() {
                    if !Path::new(&folder).is_dir() {
                        return Some(folder);
                    }
                    let coord_hwnd = app.boxes[bx_idx].coord_hwnd;
                    spawn_folder_job = Some(FolderJob {
                        coord_hwnd,
                        box_id: target_id,
                        folder,
                        files: real_files,
                        precise_insert_idx,
                        copy_only,
                        move_shortcut_sources,
                    });
                }
            }
            BoxMode::Shortcuts => {
                if precise_insert_idx.is_some() {
                    app.boxes[bx_idx]
                        .freeze_current_order_as_manual(&mut app.config.boxes[cfg_idx]);
                }
                let mut committed_norms = Vec::with_capacity(files.len());
                let mut includes_rb = false;
                let new_entries: Vec<ShortcutEntry> = files
                    .into_iter()
                    .map(|f| {
                        let is_rb = crate::config::is_recycle_bin_target(&f);
                        if is_rb {
                            includes_rb = true;
                        }
                        let p = Path::new(&f);
                        committed_norms.push(normalize_path(&f));
                        ShortcutEntry {
                            name: if is_rb {
                                "回收站".to_string()
                            } else {
                                display_name_for_entry(p, p.is_dir(), &f)
                            },
                            target: f,
                        }
                    })
                    .collect();

                let mut changed = false;
                if includes_rb && remove_recycle_bin_from_other_boxes(&mut app.config, cfg_idx) {
                    changed = true;
                }
                let target_box = &mut app.config.boxes[cfg_idx];
                if let Some(ins_idx) = precise_insert_idx {
                    if insert_shortcut_entries_at(&mut target_box.items, new_entries, ins_idx) {
                        changed = true;
                    }
                } else {
                    for entry in new_entries {
                        let norm = normalize_path(&entry.target);
                        if !target_box
                            .items
                            .iter()
                            .any(|it| normalize_path(&it.target) == norm)
                        {
                            target_box.items.push(entry);
                            changed = true;
                        }
                    }
                }
                if remove_free_for(&mut app.config, &committed_norms) {
                    changed = true;
                }
                if remove_shortcuts_for(&mut app.config, &committed_norms) {
                    changed = true;
                }
                if changed {
                    let _ = app.save_config_now();
                    app.refresh_all_boxes();
                }
            }
        }
        None
    })
    .flatten();

    if let Some(missing_folder) = missing_folder_err {
        info_dialog(
            target_hwnd,
            "无法移入文件",
            &format!(
                "目标映射文件夹不存在（可能已被重命名、移动或删除）：\n{}\n\n未移动任何文件，也未重新创建旧目录。可在格子右键重新指定映射文件夹。",
                missing_folder
            ),
        );
        return;
    }

    if let Some((title, msg)) = info_notice {
        info_dialog(target_hwnd, title, &msg);
    }

    if let Some(job) = spawn_folder_job {
        let coord_raw = job.coord_hwnd.0 as usize;
        thread::spawn(move || {
            let dest_dir = PathBuf::from(&job.folder);
            let folder_norm = normalize_path(&job.folder);
            let mut landed_norms = Vec::new();
            let mut moved_src_norms = Vec::new();
            let mut fallback_copied_count = 0usize;
            let mut failed_count = 0usize;
            // 后台线程禁止把 UI 线程 HWND 传给 SHFileOperationW，避免跨线程模态弹窗死锁
            let owner_hwnd = HWND::default();

            for src_str in &job.files {
                let src = PathBuf::from(src_str);
                if !src.exists() {
                    failed_count += 1;
                    continue;
                }
                if let Some(parent) = src.parent() {
                    if normalize_path(&parent.to_string_lossy()) == folder_norm {
                        continue;
                    }
                }
                let Some(fname) = src.file_name() else {
                    failed_count += 1;
                    continue;
                };
                let fname_str = fname.to_string_lossy();
                let src_norm = normalize_path(src_str);

                if job.copy_only {
                    let copied = if src.is_file() {
                        create_exclusive_file(&dest_dir, &fname_str, 10_000, |dst| {
                            let mut reader = fs::File::open(&src)?;
                            std::io::copy(&mut reader, dst)?;
                            Ok(())
                        })
                        .ok()
                    } else {
                        copy_or_move_files_into(
                            owner_hwnd,
                            std::slice::from_ref(src_str),
                            &dest_dir,
                            false,
                        )
                        .into_iter()
                        .next()
                        .map(PathBuf::from)
                    };
                    if let Some(dest) = copied {
                        landed_norms.push(normalize_path(&dest.to_string_lossy()));
                    } else {
                        failed_count += 1;
                    }
                } else {
                    match unique_dest_path(&dest_dir, fname) {
                        Ok(dest) => {
                            if move_file_cross_volume_no_overwrite(&src, &dest).is_ok() {
                                landed_norms.push(normalize_path(&dest.to_string_lossy()));
                                moved_src_norms.push(src_norm);
                            } else if src.is_file() {
                                // 移动失败（如只读/跨盘/被占用）回退复制：保留原文件与源入口，并记录提示用户
                                if let Ok(copied_dest) =
                                    create_exclusive_file(&dest_dir, &fname_str, 10_000, |dst| {
                                        let mut reader = fs::File::open(&src)?;
                                        std::io::copy(&mut reader, dst)?;
                                        Ok(())
                                    })
                                {
                                    landed_norms
                                        .push(normalize_path(&copied_dest.to_string_lossy()));
                                    fallback_copied_count += 1;
                                } else {
                                    failed_count += 1;
                                }
                            } else {
                                // 支持跨盘文件夹移动
                                if let Some(moved_dest) = copy_or_move_files_into(
                                    owner_hwnd,
                                    std::slice::from_ref(src_str),
                                    &dest_dir,
                                    true,
                                )
                                .into_iter()
                                .next()
                                .map(PathBuf::from)
                                {
                                    landed_norms
                                        .push(normalize_path(&moved_dest.to_string_lossy()));
                                    moved_src_norms.push(src_norm);
                                } else {
                                    failed_count += 1;
                                }
                            }
                        }
                        Err(_) => {
                            failed_count += 1;
                        }
                    }
                }
            }

            let shortcut_removals = if job.copy_only || moved_src_norms.is_empty() {
                Vec::new()
            } else {
                filter_confirmed_shortcut_removals(
                    &job.move_shortcut_sources,
                    &moved_src_norms,
                    &job.box_id,
                )
            };

            if !landed_norms.is_empty()
                || !moved_src_norms.is_empty()
                || !shortcut_removals.is_empty()
                || fallback_copied_count > 0
                || failed_count > 0
            {
                let payload = Box::new(AsyncDropResult {
                    box_id: job.box_id,
                    landed_norms,
                    moved_src_norms,
                    shortcut_removals,
                    fallback_copied_count,
                    failed_count,
                    precise_insert_idx: job.precise_insert_idx,
                });
                let ptr = Box::into_raw(payload);
                unsafe {
                    if PostMessageW(
                        HWND(coord_raw as *mut std::ffi::c_void),
                        WM_APP_ASYNC_DROP_DONE,
                        WPARAM(ptr as usize),
                        LPARAM(0),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(ptr));
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_shortcut_removals_only_drop_committed_external_sources() {
        let sources = vec![
            ("short-1".to_string(), normalize_path(r"D:\Docs\a.txt")),
            ("short-1".to_string(), normalize_path(r"D:\Docs\b.txt")),
            ("dest-box".to_string(), normalize_path(r"D:\Docs\c.txt")),
        ];
        let committed = vec![
            normalize_path(r"D:\Docs\a.txt"),
            normalize_path(r"D:\Docs\c.txt"),
        ];
        let removals = filter_confirmed_shortcut_removals(&sources, &committed, "dest-box");
        assert_eq!(
            removals,
            vec![("short-1".to_string(), normalize_path(r"D:\Docs\a.txt"))]
        );
    }

    #[test]
    fn move_removals_handle_desktop_group_move_ctrl_copy_and_recycle_bin_uniqueness() {
        use crate::config::{BoxAccent, DesktopBoxConfig, ViewMode, RECYCLE_BIN_TARGET};

        let mk_box = |id: &str, mode: BoxMode, items: Vec<&str>| DesktopBoxConfig {
            id: id.to_string(),
            title: id.to_string(),
            mode,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: items
                .into_iter()
                .map(|t| ShortcutEntry {
                    name: t.to_string(),
                    target: t.to_string(),
                })
                .collect(),
            x: 24,
            y: 24,
            width: 240,
            height: 200,
            collapsed: false,
            icon_size: 36.0,
            opacity: 40,
            sort_by: SortBy::Name,
            sort_ascending: true,
            folders_first: true,
            manual_order: Vec::new(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        };

        let lnk = r"C:\Users\demo\Desktop\Tool.lnk";
        let lnk_norm = normalize_path(lnk);
        let rb_norm = normalize_path(RECYCLE_BIN_TARGET);

        // 默认移动：DesktopGroup -> Shortcuts 应移除源 DesktopGroup 条目
        let mut cfg = AppConfig {
            boxes: vec![
                mk_box("org-apps", BoxMode::DesktopGroup, vec![lnk, RECYCLE_BIN_TARGET]),
                mk_box("box-short", BoxMode::Shortcuts, vec![lnk]),
            ],
            ..AppConfig::default()
        };
        let sources = vec![("org-apps".to_string(), lnk_norm.clone())];
        assert!(apply_move_removals_to_boxes(
            &mut cfg,
            &sources,
            std::slice::from_ref(&lnk_norm),
            "box-short",
            false
        ));
        assert_eq!(cfg.boxes[0].items.len(), 1);
        assert_eq!(cfg.boxes[0].items[0].target, RECYCLE_BIN_TARGET);

        // Ctrl 复制：保留非回收站源条目；但回收站仍强制全局唯一移除
        let mut cfg_copy = AppConfig {
            boxes: vec![
                mk_box("org-apps", BoxMode::DesktopGroup, vec![lnk, RECYCLE_BIN_TARGET]),
                mk_box("box-short", BoxMode::Shortcuts, vec![lnk, RECYCLE_BIN_TARGET]),
            ],
            ..AppConfig::default()
        };
        let sources_copy = vec![
            ("org-apps".to_string(), lnk_norm.clone()),
            ("org-apps".to_string(), rb_norm.clone()),
        ];
        assert!(apply_move_removals_to_boxes(
            &mut cfg_copy,
            &sources_copy,
            &[lnk_norm, rb_norm],
            "box-short",
            true
        ));
        assert_eq!(cfg_copy.boxes[0].items.len(), 1);
        assert_eq!(cfg_copy.boxes[0].items[0].target, lnk);
    }
}
