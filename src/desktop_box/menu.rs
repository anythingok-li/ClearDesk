use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostMessageW};

use crate::app_msg::{
    WM_APP_NEW_DESKTOP_GROUP, WM_APP_NEW_FOLDER_BOX, WM_APP_NEW_SHORTCUT_BOX,
    WM_APP_ORGANIZE_DESKTOP, WM_APP_RESTORE_LAYOUT, WM_APP_SAVE_LAYOUT,
};
use crate::config::{BoxAccent, BoxMode, ShortcutEntry, SortBy, ViewMode};
use crate::organizer::user_desktop_dir;
use crate::shell_ops::{
    clipboard_has_files, clipboard_set_files, clipboard_set_quoted_paths,
    discover_new_item_templates, recycle_file, show_file_properties,
    show_native_shell_context_menu, show_native_shell_context_menu_many,
};
use crate::ui::menu::{append_layout_memory_submenu, PopupMenuBuilder};
use crate::ui::text_input::{prompt_text_dialog_allow_empty, run_inline_text_edit};
use crate::util::{display_name_from_path, normalize_path};
use crate::win32::{
    confirm_dialog, open_in_explorer_select, pick_file_dialog, pick_folder_dialog, shell_open,
    shell_open_as_admin, supports_run_as_admin,
};

use super::file_ops::{
    create_new_item_with_template, handle_drop_into_box_at, paste_into_box,
    start_inline_rename_in_box,
};
use super::model::BoxEntry;

pub struct BoxContextMenuSnapshot {
    pub coord_hwnd: HWND,
    pub box_id: String,
    pub box_title: String,
    pub box_mode: BoxMode,
    pub view_mode: ViewMode,
    pub icon_size: f32,
    pub accent: BoxAccent,
    pub opacity: u8,
    pub collapsed: bool,
    pub sort_by: SortBy,
    pub sort_ascending: bool,
    pub folders_first: bool,
    pub show_type_badge: bool,
    pub show_item_count: bool,
    pub show_extensions: bool,
    pub show_dot_files: bool,
    pub entry_count: usize,
    pub folder_path: Option<String>,
    pub hit_entry: Option<(usize, BoxEntry)>,
    pub batch_items: Vec<(Option<String>, String)>,
    pub hit_is_pinned_dock: bool,
    pub other_move_boxes: Vec<(HWND, String, BoxMode)>,
    pub saved_layout_at: Option<String>,
    pub anchor_pt: Option<POINT>,
}

fn closest_opacity(cur: u8) -> u8 {
    let levels = [0u8, 20, 40, 60, 80, 100];
    *levels
        .iter()
        .min_by_key(|&&v| (v as i16 - cur as i16).unsigned_abs())
        .unwrap_or(&40)
}

fn closest_icon_size(cur: f32) -> i32 {
    let opts = [28i32, 36, 48];
    *opts
        .iter()
        .min_by_key(|&&v| ((v as f32) - cur).abs() as u32)
        .unwrap_or(&36)
}

fn append_sort_submenu(menu: &mut PopupMenuBuilder, snap: &BoxContextMenuSnapshot) {
    const CMD_SORT_MANUAL: usize = 460;
    const CMD_SORT_NAME: usize = 461;
    const CMD_SORT_MODIFIED: usize = 462;
    const CMD_SORT_CREATED: usize = 463;
    const CMD_SORT_TYPE: usize = 464;
    const CMD_SORT_SIZE: usize = 465;
    const CMD_SORT_ASC: usize = 466;
    const CMD_SORT_DESC: usize = 467;
    const CMD_SORT_FOLDERS_FIRST: usize = 468;

    menu.submenu("排序方式", |sub| {
        sub.radio(CMD_SORT_NAME, "按名称（自然排序）", snap.sort_by == SortBy::Name)
            .radio(CMD_SORT_MODIFIED, "按修改时间", snap.sort_by == SortBy::ModifiedTime)
            .radio(CMD_SORT_CREATED, "按创建时间", snap.sort_by == SortBy::CreatedTime)
            .radio(CMD_SORT_TYPE, "按文件类型", snap.sort_by == SortBy::FileType)
            .radio(CMD_SORT_SIZE, "按文件大小", snap.sort_by == SortBy::FileSize)
            .separator()
            .radio(
                CMD_SORT_MANUAL,
                "手动排序（格内自由拖动）",
                snap.sort_by == SortBy::Manual,
            )
            .separator();

        let (asc_label, desc_label) = match snap.sort_by {
            SortBy::Name => ("升序（A → Z）", "降序（Z → A）"),
            SortBy::ModifiedTime | SortBy::CreatedTime => {
                ("升序（最早在前）", "降序（最新在前）")
            }
            SortBy::FileType => ("升序（A → Z）", "降序（Z → A）"),
            SortBy::FileSize => ("升序（从小到大）", "降序（从大到小）"),
            SortBy::Manual => ("升序", "降序"),
        };
        if snap.sort_by == SortBy::Manual {
            sub.item_enabled(CMD_SORT_ASC, asc_label, false)
                .item_enabled(CMD_SORT_DESC, desc_label, false);
        } else {
            sub.radio(CMD_SORT_ASC, asc_label, snap.sort_ascending)
                .radio(CMD_SORT_DESC, desc_label, !snap.sort_ascending);
        }
        sub.separator().checked(
            CMD_SORT_FOLDERS_FIRST,
            "文件夹优先置顶",
            snap.folders_first,
        );
    });
}

fn append_appearance_submenu(menu: &mut PopupMenuBuilder, snap: &BoxContextMenuSnapshot) {
    const CMD_VIEW_GRID: usize = 420;
    const CMD_VIEW_LIST: usize = 421;
    const CMD_SZ_28: usize = 422;
    const CMD_SZ_36: usize = 423;
    const CMD_SZ_48: usize = 424;
    const CMD_TOGGLE_TYPE_BADGE: usize = 425;
    const CMD_TOGGLE_ITEM_COUNT: usize = 426;
    const CMD_TOGGLE_EXTENSIONS: usize = 427;
    const CMD_TOGGLE_DOT_FILES: usize = 428;

    const CMD_OPACITY_0: usize = 430;
    const CMD_OPACITY_20: usize = 431;
    const CMD_OPACITY_40: usize = 432;
    const CMD_OPACITY_60: usize = 433;
    const CMD_OPACITY_80: usize = 434;
    const CMD_OPACITY_100: usize = 435;
    const CMD_OPACITY_APPLY_ALL: usize = 439;

    const CMD_ACCENT_BLUE: usize = 440;
    const CMD_ACCENT_AMBER: usize = 441;
    const CMD_ACCENT_EMERALD: usize = 442;
    const CMD_ACCENT_VIOLET: usize = 443;

    let active_op = closest_opacity(snap.opacity);
    let active_sz = closest_icon_size(snap.icon_size);

    menu.submenu("查看与外观", |sub| {
        sub.radio(CMD_VIEW_GRID, "图标网格", snap.view_mode == ViewMode::Grid)
            .radio(CMD_VIEW_LIST, "紧凑列表", snap.view_mode == ViewMode::List)
            .separator()
            .checked(
                CMD_TOGGLE_TYPE_BADGE,
                "显示文件类型标签（列表）",
                snap.show_type_badge,
            )
            .checked(CMD_TOGGLE_ITEM_COUNT, "显示文件数量", snap.show_item_count)
            .checked(CMD_TOGGLE_EXTENSIONS, "显示文件扩展名", snap.show_extensions);
        if matches!(snap.box_mode, BoxMode::Folder | BoxMode::DesktopInbox) {
            sub.checked(
                CMD_TOGGLE_DOT_FILES,
                "显示点开头文件 (.env 等)",
                snap.show_dot_files,
            );
        }
        sub.separator()
            .submenu("图标大小", |s| {
                s.radio(CMD_SZ_28, "小（28 px）", active_sz == 28)
                    .radio(CMD_SZ_36, "中（36 px）", active_sz == 36)
                    .radio(CMD_SZ_48, "大（48 px）", active_sz == 48);
            })
            .submenu("背景透明度", |s| {
                s.radio(CMD_OPACITY_0, "0% 全透明", active_op == 0)
                    .radio(CMD_OPACITY_20, "20% 极轻透明", active_op == 20)
                    .radio(CMD_OPACITY_40, "40% 清透玻璃", active_op == 40)
                    .radio(CMD_OPACITY_60, "60% 半透暗玻璃", active_op == 60)
                    .radio(CMD_OPACITY_80, "80% 深邃暗色", active_op == 80)
                    .radio(CMD_OPACITY_100, "100% 浓墨实底", active_op == 100)
                    .separator()
                    .item(CMD_OPACITY_APPLY_ALL, "将当前浓度应用到全部格子");
            })
            .submenu("分组色条", |s| {
                s.radio(CMD_ACCENT_BLUE, "天蓝", snap.accent == BoxAccent::Blue)
                    .radio(CMD_ACCENT_AMBER, "琥珀金", snap.accent == BoxAccent::Amber)
                    .radio(
                        CMD_ACCENT_EMERALD,
                        "薄荷绿",
                        snap.accent == BoxAccent::Emerald,
                    )
                    .radio(CMD_ACCENT_VIOLET, "淡紫", snap.accent == BoxAccent::Violet);
            });
    });
}

fn append_box_settings_section(
    menu: &mut PopupMenuBuilder,
    snap: &BoxContextMenuSnapshot,
    templates: &[crate::shell_ops::NewItemTemplate],
    target_dir: Option<&str>,
    can_paste: bool,
) {
    const CMD_PASTE_HERE: usize = 304;
    const CMD_ADD_SHORTCUT: usize = 406;
    const CMD_NEW_TPL_BASE: usize = 600;
    const CMD_RENAME_BOX: usize = 401;
    const CMD_TOGGLE_COLLAPSE: usize = 402;
    const CMD_OPEN_FOLDER: usize = 404;
    const CMD_BIND_FOLDER: usize = 405;
    const CMD_NEW_DESKTOP_GROUP: usize = 450;
    const CMD_NEW_FOLDER_BOX: usize = 451;
    const CMD_NEW_SHORTCUT_BOX: usize = 452;
    const CMD_ORGANIZE_DESKTOP: usize = 453;
    const CMD_SAVE_LAYOUT: usize = 454;
    const CMD_RESTORE_LAYOUT: usize = 455;
    const CMD_DELETE_BOX: usize = 499;

    if target_dir.is_some() {
        menu.submenu("新建", |sub| {
            for (i, tpl) in templates.iter().enumerate() {
                sub.item(CMD_NEW_TPL_BASE + i, &tpl.label);
                if i == 0 {
                    sub.separator();
                }
            }
        });
        menu.item_enabled(CMD_PASTE_HERE, "粘贴到此格子\tCtrl+V", can_paste);
    } else if snap.box_mode == BoxMode::Shortcuts {
        menu.item(CMD_ADD_SHORTCUT, "添加文件/应用到此格子…");
    }

    menu.separator();
    append_sort_submenu(menu, snap);
    append_appearance_submenu(menu, snap);

    menu.separator()
        .item(CMD_RENAME_BOX, "重命名格子…")
        .item(
            CMD_TOGGLE_COLLAPSE,
            if snap.collapsed {
                "展开此格子"
            } else {
                "折叠此格子"
            },
        );

    match snap.box_mode {
        BoxMode::Folder => {
            menu.item(CMD_OPEN_FOLDER, "打开关联文件夹")
                .item(CMD_BIND_FOLDER, "更换关联文件夹…");
        }
        BoxMode::Shortcuts => {
            menu.item(CMD_BIND_FOLDER, "转为文件夹映射格子…");
        }
        BoxMode::DesktopGroup | BoxMode::DesktopInbox => {}
    }

    menu.separator().submenu("桌面管理", |sub| {
        sub.item(CMD_NEW_DESKTOP_GROUP, "新建桌面分组格子…")
            .item(CMD_NEW_FOLDER_BOX, "新建文件夹映射格子…")
            .item(CMD_NEW_SHORTCUT_BOX, "新建纯快捷方式格子")
            .separator()
            .item(CMD_ORGANIZE_DESKTOP, "一键整理桌面");
        append_layout_memory_submenu(
            sub,
            snap.saved_layout_at.as_deref(),
            CMD_SAVE_LAYOUT,
            CMD_RESTORE_LAYOUT,
        );
    });

    menu.separator()
        .item(CMD_DELETE_BOX, "移除此格子（不删文件）…");
}

fn format_remove_from_group_label_with_dirs(
    paths: &[String],
    dirs: &[std::path::PathBuf],
) -> String {
    let desktop_cnt = paths
        .iter()
        .filter(|p| crate::organizer::is_path_directly_in_dirs(std::path::Path::new(p), dirs))
        .count();
    let ext_cnt = paths.len().saturating_sub(desktop_cnt);
    if paths.len() <= 1 {
        if desktop_cnt == 1 {
            "移出此分组（退回未分类）".to_string()
        } else {
            "移出此分组（移出展示，不删原文件）".to_string()
        }
    } else if ext_cnt == 0 {
        format!("移出此分组（{} 项，退回未分类）", desktop_cnt)
    } else if desktop_cnt == 0 {
        format!("移出此分组（{} 项，移出展示，不删原文件）", ext_cnt)
    } else {
        format!(
            "移出此分组（{} 项退回未分类，{} 项移出展示）",
            desktop_cnt, ext_cnt
        )
    }
}

fn format_remove_from_group_label(paths: &[String]) -> String {
    let dirs = crate::organizer::desktop_dirs();
    format_remove_from_group_label_with_dirs(paths, &dirs)
}

fn append_move_to_box_submenu(
    menu: &mut PopupMenuBuilder,
    other_move_boxes: &[(HWND, String, BoxMode)],
    paths: &[String],
    cmd_base: usize,
    cmd_place_free: usize,
    multi_label_count: Option<usize>,
) {
    let any_desktop_file = paths.iter().any(|p| {
        let path = std::path::Path::new(p);
        path.exists() && crate::organizer::is_in_desktop_dirs(path)
    });
    menu.submenu("移动到格子", |sub| {
        for (i, (_, title, mode)) in other_move_boxes.iter().enumerate() {
            if *mode == BoxMode::DesktopInbox && !any_desktop_file {
                sub.item_enabled(cmd_base + i, &format!("{}（仅限桌面文件）", title), false);
            } else {
                sub.item(cmd_base + i, title);
            }
        }
        if !other_move_boxes.is_empty() {
            sub.separator();
        }
        let free_label = match multi_label_count {
            Some(n) => format!("放到桌面空白处（{} 项）", n),
            None => "放到桌面空白处".to_string(),
        };
        sub.item(cmd_place_free, &free_label);
    });
}

pub fn run_box_context_menu(box_hwnd: HWND, snap: BoxContextMenuSnapshot) {
    let pt = snap.anchor_pt.unwrap_or_else(|| {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    });
    let templates = discover_new_item_templates();
    let Some(mut menu) = PopupMenuBuilder::new() else {
        return;
    };

    const CMD_OPEN_ITEM: usize = 300;
    const CMD_RUNAS_ITEM: usize = 301;
    const CMD_CUT_ITEM: usize = 302;
    const CMD_COPY_ITEM: usize = 303;
    const CMD_PASTE_HERE: usize = 304;
    const CMD_RENAME_ITEM: usize = 305;
    const CMD_DELETE_ITEM: usize = 306;
    const CMD_ITEM_PROPS: usize = 307;
    const CMD_ITEM_LOC: usize = 308;
    const CMD_REMOVE_FROM_GROUP: usize = 309;
    const CMD_NATIVE_SHELL_MENU: usize = 310;
    const CMD_PIN_DOCK: usize = 311;
    const CMD_PLACE_FREE_ICON: usize = 312;
    const CMD_COPY_PATH: usize = 313;
    const CMD_MOVE_TO_BOX_BASE: usize = 700;

    const CMD_RENAME_BOX: usize = 401;
    const CMD_TOGGLE_COLLAPSE: usize = 402;
    const CMD_OPEN_FOLDER: usize = 404;
    const CMD_BIND_FOLDER: usize = 405;
    const CMD_ADD_SHORTCUT: usize = 406;

    const CMD_VIEW_GRID: usize = 420;
    const CMD_VIEW_LIST: usize = 421;
    const CMD_SZ_28: usize = 422;
    const CMD_SZ_36: usize = 423;
    const CMD_SZ_48: usize = 424;
    const CMD_TOGGLE_TYPE_BADGE: usize = 425;
    const CMD_TOGGLE_ITEM_COUNT: usize = 426;
    const CMD_TOGGLE_EXTENSIONS: usize = 427;
    const CMD_TOGGLE_DOT_FILES: usize = 428;

    const CMD_OPACITY_0: usize = 430;
    const CMD_OPACITY_20: usize = 431;
    const CMD_OPACITY_40: usize = 432;
    const CMD_OPACITY_60: usize = 433;
    const CMD_OPACITY_80: usize = 434;
    const CMD_OPACITY_100: usize = 435;
    const CMD_OPACITY_APPLY_ALL: usize = 439;

    const CMD_ACCENT_BLUE: usize = 440;
    const CMD_ACCENT_AMBER: usize = 441;
    const CMD_ACCENT_EMERALD: usize = 442;
    const CMD_ACCENT_VIOLET: usize = 443;

    const CMD_NEW_DESKTOP_GROUP: usize = 450;
    const CMD_NEW_FOLDER_BOX: usize = 451;
    const CMD_NEW_SHORTCUT_BOX: usize = 452;
    const CMD_ORGANIZE_DESKTOP: usize = 453;
    const CMD_SAVE_LAYOUT: usize = 454;
    const CMD_RESTORE_LAYOUT: usize = 455;

    const CMD_SORT_MANUAL: usize = 460;
    const CMD_SORT_NAME: usize = 461;
    const CMD_SORT_MODIFIED: usize = 462;
    const CMD_SORT_CREATED: usize = 463;
    const CMD_SORT_TYPE: usize = 464;
    const CMD_SORT_SIZE: usize = 465;
    const CMD_SORT_ASC: usize = 466;
    const CMD_SORT_DESC: usize = 467;
    const CMD_SORT_FOLDERS_FIRST: usize = 468;

    const CMD_DELETE_BOX: usize = 499;
    const CMD_NEW_TPL_BASE: usize = 600;

    let target_dir = match snap.box_mode {
        BoxMode::Folder => snap.folder_path.clone(),
        BoxMode::DesktopGroup | BoxMode::DesktopInbox => {
            user_desktop_dir().map(|p| p.to_string_lossy().to_string())
        }
        BoxMode::Shortcuts => None,
    };
    let can_paste = target_dir.is_some() && clipboard_has_files();

    let multi_count = snap.batch_items.len();
    let is_multi = multi_count > 1;
    let batch_paths: Vec<String> = snap.batch_items.iter().map(|(_, p)| p.clone()).collect();

    if is_multi && snap.hit_entry.is_some() {
        let shortcut_ids = crate::shortcut_box_ids_snapshot();
        let delete_plan = crate::build_delete_plan(&snap.batch_items, &shortcut_ids);
        let delete_label = crate::format_delete_menu_label(&delete_plan);
        menu.default_item(CMD_OPEN_ITEM, &format!("打开（{} 项）", multi_count))
            .separator()
            .item(CMD_CUT_ITEM, &format!("剪切（{} 项）\tCtrl+X", multi_count))
            .item(CMD_COPY_ITEM, &format!("复制（{} 项）\tCtrl+C", multi_count))
            .item(
                CMD_COPY_PATH,
                &format!("复制文件路径（{} 项）\tCtrl+Shift+C", multi_count),
            );
        if can_paste {
            menu.item(CMD_PASTE_HERE, "粘贴到此格子\tCtrl+V");
        }
        if snap.box_mode == BoxMode::DesktopGroup {
            let all_from_cur = snap
                .batch_items
                .iter()
                .all(|(sid, _)| sid.as_deref() == Some(snap.box_id.as_str()));
            if all_from_cur {
                let remove_label = format_remove_from_group_label(&batch_paths);
                menu.item(CMD_REMOVE_FROM_GROUP, &remove_label);
            }
        }
        menu.item(CMD_DELETE_ITEM, &delete_label);
        menu.separator();
        append_move_to_box_submenu(
            &mut menu,
            &snap.other_move_boxes,
            &batch_paths,
            CMD_MOVE_TO_BOX_BASE,
            CMD_PLACE_FREE_ICON,
            Some(multi_count),
        );
        menu.item(CMD_NATIVE_SHELL_MENU, "更多 Windows 原生选项…")
            .separator()
            .submenu("此格子设置", |sub| {
                append_box_settings_section(
                    sub,
                    &snap,
                    &templates,
                    target_dir.as_deref(),
                    can_paste,
                );
            });
    } else if snap
        .hit_entry
        .as_ref()
        .is_some_and(|(_, e)| crate::config::is_recycle_bin_target(&e.target))
    {
        const CMD_RB_OPEN: usize = 490;
        const CMD_RB_EMPTY: usize = 491;
        const CMD_RB_TO_DESKTOP: usize = 492;
        const CMD_RB_HIDE: usize = 493;

        let item_count = crate::win32::query_recycle_bin_item_count();
        let empty_label = if item_count > 0 {
            format!("清空回收站（{} 项）…", item_count)
        } else {
            "清空回收站".to_string()
        };
        let rb_target = snap.hit_entry.as_ref().unwrap().1.target.clone();
        let compatible_boxes: Vec<(HWND, String)> = snap
            .other_move_boxes
            .iter()
            .filter(|(_, _, m)| matches!(m, BoxMode::DesktopGroup | BoxMode::Shortcuts))
            .map(|(h, t, _)| (*h, t.clone()))
            .collect();

        menu.default_item(CMD_RB_OPEN, "打开回收站")
            .item_enabled(CMD_RB_EMPTY, &empty_label, item_count > 0)
            .separator()
            .item(CMD_RB_TO_DESKTOP, "移出到桌面空白处");
        if !compatible_boxes.is_empty() {
            menu.submenu("移动到格子", |sub| {
                for (i, (_, title)) in compatible_boxes.iter().enumerate() {
                    sub.item(CMD_MOVE_TO_BOX_BASE + i, title);
                }
            });
        }
        menu.separator()
            .item(CMD_RB_HIDE, "隐藏回收站图标");

        let rb_cmd = menu.track(box_hwnd, pt, false);
        if rb_cmd >= CMD_MOVE_TO_BOX_BASE
            && rb_cmd < CMD_MOVE_TO_BOX_BASE + compatible_boxes.len()
        {
            let dest_hwnd = compatible_boxes[rb_cmd - CMD_MOVE_TO_BOX_BASE].0;
            handle_drop_into_box_at(
                dest_hwnd,
                vec![rb_target.clone()],
                None,
                None,
                vec![(snap.box_id, normalize_path(&rb_target))],
            );
            return;
        }
        match rb_cmd {
            CMD_RB_OPEN => shell_open(&rb_target, ""),
            CMD_RB_EMPTY => {
                let _ = crate::win32::empty_recycle_bin(box_hwnd);
                crate::with_app_mut(|app| app.refresh_all_boxes());
            }
            CMD_RB_TO_DESKTOP => {
                let mut drop_pt = pt;
                if drop_pt.x == 0 && drop_pt.y == 0 {
                    let _ = unsafe { GetCursorPos(&mut drop_pt) };
                }
                crate::place_files_as_free_icons(
                    vec![(Some(snap.box_id), rb_target)],
                    drop_pt,
                );
            }
            CMD_RB_HIDE => {
                crate::with_app_mut(|app| app.set_recycle_bin_visible(false));
            }
            _ => {}
        }
        return;
    } else if let Some((_, ref entry)) = snap.hit_entry {
        // 命中条目：删除紧跟在剪切/复制/粘贴下方，其余低频与设置项收在后面
        menu.default_item(CMD_OPEN_ITEM, "打开");
        if supports_run_as_admin(&entry.target) {
            menu.item(CMD_RUNAS_ITEM, "以管理员身份运行");
        }
        menu.separator()
            .item(CMD_CUT_ITEM, "剪切\tCtrl+X")
            .item(CMD_COPY_ITEM, "复制\tCtrl+C")
            .item(CMD_COPY_PATH, "复制文件路径\tCtrl+Shift+C");
        if can_paste {
            menu.item(CMD_PASTE_HERE, "粘贴到此格子\tCtrl+V");
        }
        match snap.box_mode {
            BoxMode::Shortcuts => {
                menu.item(CMD_REMOVE_FROM_GROUP, "从快捷格子移出（不删原文件）\tDelete")
                    .item(CMD_DELETE_ITEM, "删除磁盘原文件（移到回收站）…");
            }
            BoxMode::DesktopGroup => {
                let remove_label = format_remove_from_group_label(std::slice::from_ref(&entry.target));
                menu.item(CMD_REMOVE_FROM_GROUP, &remove_label)
                    .item(CMD_DELETE_ITEM, "删除（移到回收站）\tDelete");
            }
            BoxMode::Folder | BoxMode::DesktopInbox => {
                menu.item(CMD_DELETE_ITEM, "删除（移到回收站）\tDelete");
            }
        }
        menu.separator()
            .item(CMD_RENAME_ITEM, "重命名\tF2")
            .item(CMD_ITEM_LOC, "在资源管理器中定位");

        append_move_to_box_submenu(
            &mut menu,
            &snap.other_move_boxes,
            std::slice::from_ref(&entry.target),
            CMD_MOVE_TO_BOX_BASE,
            CMD_PLACE_FREE_ICON,
            None,
        );

        if !snap.hit_is_pinned_dock {
            menu.item(CMD_PIN_DOCK, "固定到 Dock");
        }
        menu.item(CMD_ITEM_PROPS, "属性")
            .item(CMD_NATIVE_SHELL_MENU, "更多 Windows 原生选项…")
            .separator()
            .submenu("此格子设置", |sub| {
                append_box_settings_section(
                    sub,
                    &snap,
                    &templates,
                    target_dir.as_deref(),
                    can_paste,
                );
            });
    } else {
        append_box_settings_section(&mut menu, &snap, &templates, target_dir.as_deref(), can_paste);
    }

    let cmd = menu.track(box_hwnd, pt, false);

    if cmd >= CMD_NEW_TPL_BASE && cmd < CMD_NEW_TPL_BASE + templates.len() {
        if let Some(dir) = target_dir {
            create_new_item_with_template(
                box_hwnd,
                &snap.box_id,
                &dir,
                &templates[cmd - CMD_NEW_TPL_BASE],
            );
        }
        return;
    }

    if cmd >= CMD_MOVE_TO_BOX_BASE && cmd < CMD_MOVE_TO_BOX_BASE + snap.other_move_boxes.len() {
        let dest_hwnd = snap.other_move_boxes[cmd - CMD_MOVE_TO_BOX_BASE].0;
        let move_items = if is_multi {
            snap.batch_items
        } else if let Some((_, entry)) = snap.hit_entry {
            vec![(Some(snap.box_id.clone()), entry.target)]
        } else {
            Vec::new()
        };
        if !move_items.is_empty() {
            let paths: Vec<String> = move_items.iter().map(|(_, p)| p.clone()).collect();
            let source_pairs: Vec<(String, String)> = move_items
                .iter()
                .filter_map(|(sid, p)| sid.clone().map(|id| (id, normalize_path(p))))
                .collect();
            handle_drop_into_box_at(dest_hwnd, paths, None, None, source_pairs);
        }
        return;
    }

    let coord_hwnd = snap.coord_hwnd;
    let box_id = snap.box_id;

    match cmd {
        CMD_OPEN_ITEM => {
            if is_multi {
                crate::execute_open_items(box_hwnd, &batch_paths);
            } else if let Some((_, entry)) = snap.hit_entry {
                shell_open(&entry.target, "");
            }
        }
        CMD_RUNAS_ITEM => {
            if let Some((_, entry)) = snap.hit_entry {
                shell_open_as_admin(box_hwnd, &entry.target, "");
            }
        }
        CMD_CUT_ITEM => {
            if is_multi {
                let _ = clipboard_set_files(box_hwnd, &batch_paths, true);
            } else if let Some((_, entry)) = snap.hit_entry {
                let _ = clipboard_set_files(box_hwnd, &[entry.target], true);
            }
        }
        CMD_COPY_ITEM => {
            if is_multi {
                let _ = clipboard_set_files(box_hwnd, &batch_paths, false);
            } else if let Some((_, entry)) = snap.hit_entry {
                let _ = clipboard_set_files(box_hwnd, &[entry.target], false);
            }
        }
        CMD_COPY_PATH => {
            if is_multi {
                let _ = clipboard_set_quoted_paths(box_hwnd, &batch_paths);
            } else if let Some((_, entry)) = snap.hit_entry {
                let _ = clipboard_set_quoted_paths(box_hwnd, &[entry.target]);
            }
        }
        CMD_PASTE_HERE => {
            if let Some(dir) = target_dir {
                paste_into_box(box_hwnd, &box_id, snap.box_mode, &dir);
            }
        }
        CMD_RENAME_ITEM => {
            if let Some((_, entry)) = snap.hit_entry {
                start_inline_rename_in_box(box_hwnd, &entry.target);
            }
        }
        CMD_DELETE_ITEM => {
            if is_multi {
                let shortcut_ids = crate::shortcut_box_ids_snapshot();
                crate::execute_delete_selected_items(box_hwnd, snap.batch_items, &shortcut_ids);
            } else if let Some((_, entry)) = snap.hit_entry {
                let proceed = if snap.box_mode == BoxMode::Shortcuts {
                    confirm_dialog(
                        box_hwnd,
                        "确认删除磁盘原文件",
                        &format!(
                            "此格子是纯快捷格子。确定要把原文件移到回收站吗？\n\n{}\n\n（如果只是想从格子移出，请点取消并选「从快捷格子移出」）",
                            entry.target
                        ),
                    )
                } else {
                    true
                };
                if proceed && recycle_file(box_hwnd, &entry.target) {
                    crate::with_app_mut(|app| app.refresh_all_boxes_after_delete());
                }
            }
        }
        CMD_ITEM_PROPS => {
            if let Some((_, entry)) = snap.hit_entry {
                show_file_properties(box_hwnd, &entry.target);
            }
        }
        CMD_ITEM_LOC => {
            if let Some((_, entry)) = snap.hit_entry {
                open_in_explorer_select(&entry.target);
            }
        }
        CMD_NATIVE_SHELL_MENU => {
            if is_multi {
                show_native_shell_context_menu_many(box_hwnd, &batch_paths, pt);
                crate::with_app_mut(|app| app.refresh_all_boxes());
            } else if let Some((_, entry)) = snap.hit_entry {
                show_native_shell_context_menu(box_hwnd, &entry.target, pt);
                crate::with_app_mut(|app| app.refresh_all_boxes());
            }
        }
        CMD_PIN_DOCK => {
            if let Some((_, entry)) = snap.hit_entry {
                crate::with_app_mut(|app| app.pin_file_to_dock(entry.target));
            }
        }
        CMD_PLACE_FREE_ICON => {
            let mut drop_pt = pt;
            drop_pt.x += 18;
            drop_pt.y += 18;
            if is_multi {
                crate::place_files_as_free_icons(snap.batch_items, drop_pt);
            } else if let Some((_, entry)) = snap.hit_entry {
                crate::place_file_as_free_icon(&box_id, &entry.target, drop_pt);
            }
        }
        CMD_REMOVE_FROM_GROUP => {
            let norms: std::collections::HashSet<String> = if is_multi {
                snap.batch_items
                    .iter()
                    .filter(|(sid, _)| sid.as_deref() == Some(box_id.as_str()))
                    .map(|(_, p)| normalize_path(p))
                    .collect()
            } else if let Some((_, entry)) = snap.hit_entry {
                std::iter::once(normalize_path(&entry.target)).collect()
            } else {
                std::collections::HashSet::new()
            };
            if !norms.is_empty() {
                crate::with_app_mut(|app| {
                    if let Some(bcfg) = app.config.boxes.iter_mut().find(|b| b.id == box_id) {
                        bcfg.items
                            .retain(|it| !norms.contains(&normalize_path(&it.target)));
                        let _ = app.save_config_now();
                        // 同步刷新全部格子，确保「桌面未分类」实时显示退回的桌面文件
                        app.refresh_all_boxes();
                    }
                });
            }
        }
        CMD_RENAME_BOX => {
            let inline_rect = crate::with_app_mut(|app| {
                app.boxes
                    .iter()
                    .find(|b| b.id == box_id)
                    .and_then(|b| b.inline_title_rename_rect())
            })
            .flatten();
            let edited = if let Some(rect) = inline_rect {
                run_inline_text_edit(box_hwnd, rect, &snap.box_title, -1, false, 13, true)
            } else {
                prompt_text_dialog_allow_empty(
                    box_hwnd,
                    "重命名格子",
                    "请输入新的格子名称（可留空）：",
                    &snap.box_title,
                )
            };
            if let Some(new_title) = edited {
                let trimmed = new_title.trim().to_string();
                if trimmed != snap.box_title {
                    crate::mutate_box(&box_id, |bcfg| {
                        bcfg.title = trimmed;
                    });
                }
            }
        }
        CMD_TOGGLE_COLLAPSE => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.collapsed = !bcfg.collapsed;
            });
        }
        CMD_VIEW_GRID | CMD_VIEW_LIST => {
            let vm = if cmd == CMD_VIEW_GRID {
                ViewMode::Grid
            } else {
                ViewMode::List
            };
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.view_mode = vm;
            });
        }
        CMD_SZ_28 | CMD_SZ_36 | CMD_SZ_48 => {
            let sz = match cmd {
                CMD_SZ_28 => 28.0,
                CMD_SZ_48 => 48.0,
                _ => 36.0,
            };
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.icon_size = sz;
            });
        }
        CMD_TOGGLE_TYPE_BADGE => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.show_type_badge = !bcfg.show_type_badge;
            });
        }
        CMD_TOGGLE_ITEM_COUNT => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.show_item_count = !bcfg.show_item_count;
            });
        }
        CMD_TOGGLE_EXTENSIONS => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.show_extensions = !bcfg.show_extensions;
            });
        }
        CMD_TOGGLE_DOT_FILES => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.show_dot_files = !bcfg.show_dot_files;
            });
        }
        CMD_SORT_MANUAL => {
            crate::with_app_mut(|app| {
                if let Some(cfg_idx) = app.config.boxes.iter().position(|b| b.id == box_id) {
                    if let Some(bx) = app.boxes.iter().find(|b| b.id == box_id) {
                        bx.freeze_current_order_as_manual(&mut app.config.boxes[cfg_idx]);
                    } else {
                        app.config.boxes[cfg_idx].sort_by = SortBy::Manual;
                    }
                    let _ = app.save_config_now();
                    app.refresh_all_boxes();
                }
            });
        }
        CMD_SORT_NAME => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.sort_by = SortBy::Name;
                bcfg.sort_ascending = true;
            });
        }
        CMD_SORT_MODIFIED => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.sort_by = SortBy::ModifiedTime;
                bcfg.sort_ascending = false;
            });
        }
        CMD_SORT_CREATED => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.sort_by = SortBy::CreatedTime;
                bcfg.sort_ascending = false;
            });
        }
        CMD_SORT_TYPE => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.sort_by = SortBy::FileType;
                bcfg.sort_ascending = true;
            });
        }
        CMD_SORT_SIZE => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.sort_by = SortBy::FileSize;
                bcfg.sort_ascending = false;
            });
        }
        CMD_SORT_ASC | CMD_SORT_DESC => {
            let asc = cmd == CMD_SORT_ASC;
            crate::mutate_box(&box_id, |bcfg| {
                if bcfg.sort_by != SortBy::Manual {
                    bcfg.sort_ascending = asc;
                }
            });
        }
        CMD_SORT_FOLDERS_FIRST => {
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.folders_first = !bcfg.folders_first;
            });
        }
        CMD_OPACITY_0 | CMD_OPACITY_20 | CMD_OPACITY_40 | CMD_OPACITY_60 | CMD_OPACITY_80
        | CMD_OPACITY_100 => {
            let val = match cmd {
                CMD_OPACITY_0 => 0,
                CMD_OPACITY_20 => 20,
                CMD_OPACITY_40 => 40,
                CMD_OPACITY_60 => 60,
                CMD_OPACITY_80 => 80,
                _ => 100,
            };
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.opacity = val;
            });
        }
        CMD_OPACITY_APPLY_ALL => {
            let op = snap.opacity;
            crate::with_app_mut(|app| {
                for b in &mut app.config.boxes {
                    b.opacity = op;
                }
                let _ = app.save_config_now();
                app.refresh_all_boxes();
            });
        }
        CMD_ACCENT_BLUE | CMD_ACCENT_AMBER | CMD_ACCENT_EMERALD | CMD_ACCENT_VIOLET => {
            let acc = match cmd {
                CMD_ACCENT_BLUE => BoxAccent::Blue,
                CMD_ACCENT_AMBER => BoxAccent::Amber,
                CMD_ACCENT_EMERALD => BoxAccent::Emerald,
                _ => BoxAccent::Violet,
            };
            crate::mutate_box(&box_id, |bcfg| {
                bcfg.accent = acc;
            });
        }
        CMD_OPEN_FOLDER => {
            if let Some(dir) = target_dir {
                shell_open(&dir, "");
            }
        }
        CMD_BIND_FOLDER => {
            if let Some(folder) = pick_folder_dialog(box_hwnd, "选择要映射到此格子的文件夹") {
                let title = display_name_from_path(&folder);
                crate::mutate_box(&box_id, |bcfg| {
                    bcfg.mode = BoxMode::Folder;
                    bcfg.folder_path = Some(folder);
                    bcfg.title = title;
                });
            }
        }
        CMD_ADD_SHORTCUT => {
            if let Some(file) = pick_file_dialog(box_hwnd, "选择要添加到此格子的快捷方式或文件")
            {
                let name = display_name_from_path(&file);
                crate::mutate_box(&box_id, |bcfg| {
                    let norm = normalize_path(&file);
                    if !bcfg.items.iter().any(|it| normalize_path(&it.target) == norm) {
                        bcfg.items.push(ShortcutEntry { name, target: file });
                    }
                });
            }
        }
        CMD_NEW_DESKTOP_GROUP => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_NEW_DESKTOP_GROUP, WPARAM(0), LPARAM(0));
        },
        CMD_ORGANIZE_DESKTOP => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_ORGANIZE_DESKTOP, WPARAM(0), LPARAM(0));
        },
        CMD_SAVE_LAYOUT => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_SAVE_LAYOUT, WPARAM(0), LPARAM(0));
        },
        CMD_RESTORE_LAYOUT => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_RESTORE_LAYOUT, WPARAM(0), LPARAM(0));
        },
        CMD_NEW_FOLDER_BOX => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_NEW_FOLDER_BOX, WPARAM(0), LPARAM(0));
        },
        CMD_NEW_SHORTCUT_BOX => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_NEW_SHORTCUT_BOX, WPARAM(0), LPARAM(0));
        },
        CMD_DELETE_BOX => {
            let proceed = if snap.entry_count > 0 {
                confirm_dialog(
                    box_hwnd,
                    "确认移除格子",
                    &format!(
                        "确定要移除格子「{}」（当前含 {} 项）吗？\n\n仅移除此格子视图，绝不会删除桌面或磁盘上的真实文件。",
                        snap.box_title, snap.entry_count
                    ),
                )
            } else {
                true
            };
            if proceed {
                crate::remove_box_by_id(&box_id);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn remove_from_group_label_distinguishes_desktop_external_and_mixed_items() {
        let dirs = vec![PathBuf::from(r"C:\Users\demo\Desktop")];
        let desk = r"C:\Users\demo\Desktop\note.txt".to_string();
        let ext = r"D:\Work\spec.pdf".to_string();

        assert_eq!(
            format_remove_from_group_label_with_dirs(std::slice::from_ref(&desk), &dirs),
            "移出此分组（退回未分类）"
        );
        assert_eq!(
            format_remove_from_group_label_with_dirs(std::slice::from_ref(&ext), &dirs),
            "移出此分组（移出展示，不删原文件）"
        );
        assert_eq!(
            format_remove_from_group_label_with_dirs(&[desk.clone(), ext.clone()], &dirs),
            "移出此分组（1 项退回未分类，1 项移出展示）"
        );
        assert_eq!(
            format_remove_from_group_label_with_dirs(&[ext.clone(), r"E:\a.zip".to_string()], &dirs),
            "移出此分组（2 项，移出展示，不删原文件）"
        );
    }
}
