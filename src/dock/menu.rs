use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostMessageW};

use crate::app_msg::{
    WM_APP_NEW_DESKTOP_GROUP, WM_APP_ORGANIZE_DESKTOP, WM_APP_RESTORE_LAYOUT, WM_APP_SAVE_LAYOUT,
    WM_APP_TOGGLE_CLOCK, WM_APP_WINDOWS_CHANGED,
};
use crate::config::DockPositionMode;
use crate::shell_ops::{clipboard_set_quoted_paths, show_native_shell_context_menu};
use crate::tracker::{activate_window, close_window, toggle_or_focus_windows};
use crate::ui::menu::{append_layout_memory_submenu, PopupMenuBuilder};
use crate::win32::{
    confirm_dialog, find_running_processes_for_target, open_in_explorer_select, pick_file_dialog,
    resolve_aumid_to_installed_exe, resolve_windowsapps_aumid_and_exe, shell_open,
    shell_open_as_admin, supports_run_as_admin, terminate_app_processes, TargetProcessInfo,
};

use super::DockItem;

pub struct DockContextMenuSnapshot {
    pub coord_hwnd: HWND,
    pub item: Option<DockItem>,
    pub bg_opacity: u8,
    pub icon_size: f32,
    pub show_running_apps: bool,
    pub always_on_top: bool,
    pub position_mode: DockPositionMode,
    pub position_locked: bool,
    pub has_custom_pos: bool,
    pub clock_enabled: bool,
    pub saved_layout_at: Option<String>,
}

/// 统一解析 Dock 项用于「复制文件路径」的真实物理路径：
/// - 普通磁盘文件/快捷方式/文件夹直接返回其自身路径（与 Windows 资源管理器一致）；
/// - Microsoft Store / MSIX 商店应用（`shell:AppsFolder\<AUMID>` 或旧版 WindowsApps 路径）自动解析最新已安装 `.exe` 物理路径；
/// - 若目标缺失则回退至当前运行窗口的非 `ApplicationFrameHost` 物理镜像路径。
pub(crate) fn resolve_dock_copy_path(item: &DockItem) -> Option<String> {
    if let Some(raw_target) = item.target.as_deref() {
        let trimmed = raw_target.trim();
        let lower = trimmed.to_ascii_lowercase();
        const APPS_PREFIX: &str = "shell:appsfolder\\";
        if lower.starts_with(APPS_PREFIX) {
            let aumid = &trimmed[APPS_PREFIX.len()..];
            if let Some(exe) = resolve_aumid_to_installed_exe(aumid) {
                return Some(exe);
            }
        } else if !lower.starts_with("shell:") && !trimmed.is_empty() {
            if std::path::Path::new(trimmed).exists() {
                return Some(trimmed.to_string());
            }
            if let Some((_, Some(latest_exe))) = resolve_windowsapps_aumid_and_exe(trimmed) {
                return Some(latest_exe);
            }
        }
    }
    for w in &item.windows {
        if let Some(ref exe) = w.exe_path {
            let trimmed = exe.trim();
            let lower = trimmed.to_ascii_lowercase();
            if !trimmed.is_empty()
                && !lower.ends_with("\\applicationframehost.exe")
                && std::path::Path::new(trimmed).exists()
            {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// 统一计算 Dock 项允许强制结束的进程名单：
/// 仅采信已核实的直接 .exe（或 .lnk -> .exe）及精确匹配窗口句柄，且不受「显示运行应用」开关影响。
pub(crate) fn resolve_menu_target_processes(item: &DockItem) -> Vec<TargetProcessInfo> {
    let exact_hwnds: Vec<HWND> = item.closable_windows().iter().map(|w| w.hwnd).collect();
    let verified_target = item
        .target
        .as_deref()
        .and_then(crate::win32::resolve_verified_direct_exe);
    find_running_processes_for_target(verified_target.as_deref(), &exact_hwnds)
}

fn closest_bg_opacity(cur: u8) -> u8 {
    let opts = [0u8, 25, 50, 75];
    *opts
        .iter()
        .min_by_key(|&&v| (v as i16 - cur as i16).unsigned_abs())
        .unwrap_or(&25)
}

fn closest_icon_size(cur: f32) -> i32 {
    let opts = [34i32, 40, 48];
    *opts
        .iter()
        .min_by_key(|&&v| ((v as f32) - cur).abs() as u32)
        .unwrap_or(&40)
}

#[allow(clippy::too_many_arguments)]
fn append_dock_settings_items(
    menu: &mut PopupMenuBuilder,
    snap: &DockContextMenuSnapshot,
    cmd_bg: (usize, usize, usize, usize),
    cmd_sz: (usize, usize, usize),
    cmd_pos: (usize, usize, usize, usize, usize),
    cmd_show_running: usize,
    cmd_topmost: usize,
) {
    let active_bg = closest_bg_opacity(snap.bg_opacity);
    let active_sz = closest_icon_size(snap.icon_size);
    menu.submenu("背景浓度", |sub| {
        sub.radio(cmd_bg.0, "0% 完全透明（仅留图标）", active_bg == 0)
            .radio(cmd_bg.1, "25% 轻透玻璃", active_bg == 25)
            .radio(cmd_bg.2, "50% 半透暗玻璃", active_bg == 50)
            .radio(cmd_bg.3, "75% 深色磨砂", active_bg == 75);
    })
    .submenu("图标大小", |sub| {
        sub.radio(cmd_sz.0, "小（34 px）", active_sz == 34)
            .radio(cmd_sz.1, "中（40 px）", active_sz == 40)
            .radio(cmd_sz.2, "大（48 px）", active_sz == 48);
    })
    .submenu("Dock 位置", |sub| {
        sub.radio(
            cmd_pos.0,
            "正下方跟随任务栏（默认）",
            snap.position_mode == DockPositionMode::FollowTaskbar,
        )
        .radio(
            cmd_pos.1,
            "固定在正下方（预留任务栏高度）",
            snap.position_mode == DockPositionMode::FixedBottom,
        )
        .radio(
            cmd_pos.2,
            "自定义位置",
            snap.position_mode == DockPositionMode::Custom,
        )
        .separator()
        .item_enabled(
            cmd_pos.4,
            "重置到屏幕正下方",
            snap.position_mode != DockPositionMode::FollowTaskbar
                || !snap.position_locked
                || snap.has_custom_pos,
        );
    })
    .checked(cmd_pos.3, "锁定 Dock 位置", snap.position_locked)
    .checked(cmd_show_running, "显示运行中应用", snap.show_running_apps)
    .checked(
        cmd_topmost,
        "始终置顶（全屏自动避让）",
        snap.always_on_top,
    );
}

pub fn run_dock_context_menu(dock_hwnd: HWND, snap: DockContextMenuSnapshot) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let Some(mut menu) = PopupMenuBuilder::new() else {
        return;
    };

    const CMD_PRIMARY: usize = 101;
    const CMD_NEW_INSTANCE: usize = 102;
    const CMD_RUN_ADMIN: usize = 103;
    const CMD_PIN_TOGGLE: usize = 104;
    const CMD_OPEN_LOC: usize = 105;
    const CMD_NATIVE_MENU: usize = 106;
    const CMD_CLOSE_WIN: usize = 107;
    const CMD_QUIT_APP: usize = 108;
    const CMD_COPY_PATH: usize = 109;

    const CMD_BG_0: usize = 150;
    const CMD_BG_25: usize = 151;
    const CMD_BG_50: usize = 152;
    const CMD_BG_75: usize = 153;
    const CMD_SZ_34: usize = 154;
    const CMD_SZ_40: usize = 155;
    const CMD_SZ_48: usize = 156;
    const CMD_TOGGLE_RUNNING: usize = 159;
    const CMD_TOGGLE_TOPMOST: usize = 160;
    const CMD_TOGGLE_CLOCK: usize = 161;
    const CMD_POS_FOLLOW: usize = 162;
    const CMD_POS_FIXED: usize = 163;
    const CMD_POS_CUSTOM: usize = 164;
    const CMD_TOGGLE_LOCK: usize = 165;
    const CMD_POS_RESET: usize = 166;

    const CMD_ADD_APP: usize = 201;
    const CMD_ORGANIZE: usize = 202;
    const CMD_NEW_BOX: usize = 203;
    const CMD_SAVE_LAYOUT: usize = 204;
    const CMD_RESTORE_LAYOUT: usize = 205;
    const CMD_SWITCH_WIN_BASE: usize = 1000;

    let app_procs: Vec<TargetProcessInfo> = snap
        .item
        .as_ref()
        .map(resolve_menu_target_processes)
        .unwrap_or_default();
    let copyable_fs_path: Option<String> = snap.item.as_ref().and_then(resolve_dock_copy_path);

    if let Some(ref it) = snap.item {
        let real_fs_path = it.target.as_deref().filter(|t| {
            !t.to_ascii_lowercase().starts_with("shell:") && std::path::Path::new(t).exists()
        });

        // 1. 高频启动/切换区（加粗默认）
        if it.is_running() {
            if it.windows.len() > 1 {
                menu.default_item(CMD_PRIMARY, "轮换下一个窗口");
                menu.submenu(&format!("切换指定窗口（{} 个）", it.windows.len()), |sub| {
                    for (idx, w) in it.windows.iter().take(12).enumerate() {
                        let raw = w.title.trim();
                        let truncated: String = if raw.chars().count() > 36 {
                            format!("{}…", raw.chars().take(36).collect::<String>())
                        } else if raw.is_empty() {
                            format!("窗口 {}", idx + 1)
                        } else {
                            raw.to_string()
                        };
                        let label = if w.is_foreground && !w.is_minimized {
                            format!("● {}", truncated)
                        } else if w.is_minimized {
                            format!("[最小化] {}", truncated)
                        } else {
                            truncated
                        };
                        sub.item(CMD_SWITCH_WIN_BASE + idx, &label);
                    }
                });
            } else {
                menu.default_item(CMD_PRIMARY, "切换 / 最小化窗口");
            }
            if it.target.is_some() {
                menu.item(CMD_NEW_INSTANCE, "打开新实例\tShift+左键");
            }
        } else if it.target.is_some() {
            menu.default_item(CMD_PRIMARY, "打开");
        }
        if let Some(t) = real_fs_path {
            if supports_run_as_admin(t) {
                menu.item(CMD_RUN_ADMIN, "以管理员身份运行");
            }
        }

        // 2. 路径复制、固定与文件位置区
        menu.separator();
        if copyable_fs_path.is_some() {
            menu.item(CMD_COPY_PATH, "复制文件路径");
        }
        if it.pinned_index.is_some() {
            menu.item(CMD_PIN_TOGGLE, "从 Dock 取消固定");
        } else if it.target.is_some() {
            menu.item(CMD_PIN_TOGGLE, "固定到 Dock");
        }
        if real_fs_path.is_some() {
            menu.item(CMD_OPEN_LOC, "打开文件所在位置")
                .item(CMD_NATIVE_MENU, "更多 Windows 原生选项…");
        }

        // 3. 温和关闭与危险强杀彻底分隔，且仅针对精确匹配窗口开放，消除误关/误杀风险
        let closable = it.closable_windows();
        if !closable.is_empty() {
            let close_label = if closable.len() > 1 {
                format!("关闭全部 {} 个窗口", closable.len())
            } else {
                "关闭窗口".to_string()
            };
            menu.separator().item(CMD_CLOSE_WIN, &close_label);
        }
        if !app_procs.is_empty() {
            let quit_label = if app_procs.len() > 1 {
                format!("强制结束 {} 个进程…", app_procs.len())
            } else {
                "强制结束进程…".to_string()
            };
            menu.separator().item(CMD_QUIT_APP, &quit_label);
        }

        // 4. 低频 Dock 设置折叠入子菜单
        menu.separator().submenu("Dock 设置", |sub| {
            append_dock_settings_items(
                sub,
                &snap,
                (CMD_BG_0, CMD_BG_25, CMD_BG_50, CMD_BG_75),
                (CMD_SZ_34, CMD_SZ_40, CMD_SZ_48),
                (
                    CMD_POS_FOLLOW,
                    CMD_POS_FIXED,
                    CMD_POS_CUSTOM,
                    CMD_TOGGLE_LOCK,
                    CMD_POS_RESET,
                ),
                CMD_TOGGLE_RUNNING,
                CMD_TOGGLE_TOPMOST,
            );
            sub.separator().item(CMD_ADD_APP, "添加程序到 Dock…");
        });
    } else {
        // 空白处右键菜单
        menu.item(CMD_ADD_APP, "添加程序到 Dock…").separator();
        append_dock_settings_items(
            &mut menu,
            &snap,
            (CMD_BG_0, CMD_BG_25, CMD_BG_50, CMD_BG_75),
            (CMD_SZ_34, CMD_SZ_40, CMD_SZ_48),
            (
                CMD_POS_FOLLOW,
                CMD_POS_FIXED,
                CMD_POS_CUSTOM,
                CMD_TOGGLE_LOCK,
                CMD_POS_RESET,
            ),
            CMD_TOGGLE_RUNNING,
            CMD_TOGGLE_TOPMOST,
        );
        menu.separator().submenu("桌面快捷", |sub| {
            sub.checked(CMD_TOGGLE_CLOCK, "显示桌面时钟", snap.clock_enabled)
                .item(CMD_ORGANIZE, "一键整理桌面")
                .item(CMD_NEW_BOX, "新建桌面分组格子…")
                .separator();
            append_layout_memory_submenu(
                sub,
                snap.saved_layout_at.as_deref(),
                CMD_SAVE_LAYOUT,
                CMD_RESTORE_LAYOUT,
            );
        });
    }

    let cmd = menu.track(dock_hwnd, pt, true);
    let coord_hwnd = snap.coord_hwnd;

    match cmd {
        c if c >= CMD_SWITCH_WIN_BASE && c < CMD_SWITCH_WIN_BASE + 12 => {
            if let Some(it) = &snap.item {
                if let Some(w) = it.windows.get(c - CMD_SWITCH_WIN_BASE) {
                    activate_window(w.hwnd);
                }
            }
        }
        CMD_PRIMARY => {
            if let Some(it) = &snap.item {
                if !it.windows.is_empty() {
                    if !toggle_or_focus_windows(&it.windows) {
                        if let Some(t) = &it.target {
                            shell_open(t, &it.args);
                        }
                    }
                } else if let Some(t) = &it.target {
                    shell_open(t, &it.args);
                }
            }
        }
        CMD_NEW_INSTANCE => {
            if let Some(it) = &snap.item {
                if let Some(t) = &it.target {
                    shell_open(t, &it.args);
                }
            }
        }
        CMD_RUN_ADMIN => {
            if let Some(it) = &snap.item {
                if let Some(t) = &it.target {
                    shell_open_as_admin(dock_hwnd, t, &it.args);
                }
            }
        }
        CMD_COPY_PATH => {
            if let Some(path) = copyable_fs_path {
                let _ = clipboard_set_quoted_paths(dock_hwnd, &[path]);
            }
        }
        CMD_OPEN_LOC => {
            if let Some(it) = &snap.item {
                if let Some(t) = &it.target {
                    open_in_explorer_select(t);
                }
            }
        }
        CMD_NATIVE_MENU => {
            if let Some(it) = &snap.item {
                if let Some(t) = &it.target {
                    show_native_shell_context_menu(dock_hwnd, t, pt);
                }
            }
        }
        CMD_CLOSE_WIN => {
            if let Some(it) = &snap.item {
                for w in it.closable_windows() {
                    close_window(w.hwnd);
                }
            }
        }
        CMD_QUIT_APP => {
            if !app_procs.is_empty() {
                let mut unique_paths: Vec<&str> = Vec::new();
                for p in &app_procs {
                    if !unique_paths.contains(&p.exe_path.as_str()) {
                        unique_paths.push(&p.exe_path);
                    }
                }
                let path_preview = unique_paths
                    .iter()
                    .take(3)
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n");
                let prompt = format!(
                    "确定要强制结束以下 {} 个进程吗？（未保存的数据将会丢失）\n\n{}",
                    app_procs.len(),
                    path_preview
                );
                if confirm_dialog(dock_hwnd, "确认强制结束进程", &prompt) {
                    let _ = terminate_app_processes(&app_procs);
                    unsafe {
                        let _ = PostMessageW(coord_hwnd, WM_APP_WINDOWS_CHANGED, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        CMD_PIN_TOGGLE => {
            if let Some(it) = snap.item {
                if let Some(pi) = it.pinned_index {
                    crate::mutate_config_and_refresh_dock(|cfg| {
                        if pi < cfg.dock.pinned.len() {
                            cfg.dock.pinned.remove(pi);
                        }
                    });
                } else if let Some(target) = it.target {
                    let label = it.label;
                    let resolved = crate::win32::resolve_effective_exe(&target);
                    let (norm_target, norm_resolved) =
                        crate::normalize_dock_pin_target(target, resolved);
                    crate::mutate_config_and_refresh_dock(|cfg| {
                        cfg.pin_dock_item(Some(label), norm_target, String::new(), norm_resolved);
                    });
                }
            }
        }
        CMD_BG_0 | CMD_BG_25 | CMD_BG_50 | CMD_BG_75 => {
            let val = match cmd {
                CMD_BG_0 => 0,
                CMD_BG_25 => 25,
                CMD_BG_50 => 50,
                _ => 75,
            };
            crate::mutate_config_and_refresh_dock(|cfg| {
                cfg.dock.bg_opacity = val;
            });
        }
        CMD_SZ_34 | CMD_SZ_40 | CMD_SZ_48 => {
            let sz = match cmd {
                CMD_SZ_34 => 34.0,
                CMD_SZ_48 => 48.0,
                _ => 40.0,
            };
            crate::mutate_config_and_refresh_dock(|cfg| {
                cfg.dock.icon_size = sz;
            });
        }
        CMD_TOGGLE_RUNNING => {
            crate::mutate_config_and_refresh_dock(|cfg| {
                cfg.dock.show_running_apps = !cfg.dock.show_running_apps;
            });
        }
        CMD_TOGGLE_TOPMOST => {
            crate::with_app_mut(|app| {
                app.config.dock.always_on_top = !app.config.dock.always_on_top;
                let _ = app.save_config_now();
                app.dock.update_z_order(&app.config);
                if !app.config.dock.always_on_top {
                    app.sync_desktop_layer_z_order(true);
                }
            });
        }
        CMD_POS_FOLLOW => {
            crate::with_app_mut(|app| {
                app.config.dock.position_mode = DockPositionMode::FollowTaskbar;
                app.config.dock.position_locked = true;
                let _ = app.save_config_now();
                app.dock.snap_to_target_layout(&app.gpu, &app.config);
                app.dock.update_z_order(&app.config);
            });
        }
        CMD_POS_FIXED => {
            crate::with_app_mut(|app| {
                app.config.dock.position_mode = DockPositionMode::FixedBottom;
                app.config.dock.position_locked = true;
                let _ = app.save_config_now();
                app.dock.snap_to_target_layout(&app.gpu, &app.config);
                app.dock.update_z_order(&app.config);
            });
        }
        CMD_POS_CUSTOM => {
            crate::with_app_mut(|app| {
                if app.config.dock.custom_x.is_some() && app.config.dock.custom_y.is_some() {
                    app.config.dock.position_mode = DockPositionMode::Custom;
                } else {
                    app.config.dock.position_locked = false;
                    app.dock.recompute_targets(&app.config);
                }
                let _ = app.save_config_now();
                app.dock.snap_to_target_layout(&app.gpu, &app.config);
                app.dock.update_z_order(&app.config);
            });
        }
        CMD_TOGGLE_LOCK => {
            crate::with_app_mut(|app| {
                app.config.dock.position_locked = !app.config.dock.position_locked;
                let _ = app.save_config_now();
                app.dock.recompute_targets(&app.config);
                app.dock.relayout_and_render(&app.gpu, &app.config);
            });
        }
        CMD_POS_RESET => {
            crate::with_app_mut(|app| {
                app.config.dock.position_mode = DockPositionMode::FollowTaskbar;
                app.config.dock.custom_x = None;
                app.config.dock.custom_y = None;
                app.config.dock.position_locked = true;
                let _ = app.save_config_now();
                app.dock.snap_to_target_layout(&app.gpu, &app.config);
                app.dock.update_z_order(&app.config);
            });
        }
        CMD_TOGGLE_CLOCK => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_TOGGLE_CLOCK, WPARAM(0), LPARAM(0));
        },
        CMD_ADD_APP => {
            if let Some(path) = pick_file_dialog(dock_hwnd, "选择要固定到 Dock 的程序或快捷方式")
            {
                let p = std::path::Path::new(&path);
                let name = crate::util::display_name_for_entry(p, p.is_dir(), &path);
                let resolved = crate::win32::resolve_effective_exe(&path);
                let (norm_target, norm_resolved) =
                    crate::normalize_dock_pin_target(path, resolved);
                // 统一通过 AppConfig::pin_dock_item 去重添加
                crate::mutate_config_and_refresh_dock(|cfg| {
                    cfg.pin_dock_item(Some(name), norm_target, String::new(), norm_resolved);
                });
            }
        }
        CMD_ORGANIZE => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_ORGANIZE_DESKTOP, WPARAM(0), LPARAM(0));
        },
        CMD_NEW_BOX => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_NEW_DESKTOP_GROUP, WPARAM(0), LPARAM(0));
        },
        CMD_SAVE_LAYOUT => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_SAVE_LAYOUT, WPARAM(0), LPARAM(0));
        },
        CMD_RESTORE_LAYOUT => unsafe {
            let _ = PostMessageW(coord_hwnd, WM_APP_RESTORE_LAYOUT, WPARAM(0), LPARAM(0));
        },
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DockPin;
    use crate::dock::matcher::{compute_pin_match_info, match_pinned_windows};
    use crate::tracker::RunningWindow;
    use crate::util::normalize_path;
    use std::collections::HashSet;
    use std::os::windows::process::CommandExt;

    #[test]
    fn dock_scripts_never_enter_closable_or_kill_list_regardless_of_show_running_toggle() {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let dir = std::env::temp_dir().join(format!(
            "cleardesk_dock_safety_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let probe_exe = dir.join("dock_probe_app.exe");
        std::fs::copy(r"C:\Windows\System32\ping.exe", &probe_exe).unwrap();

        let comment_cmd = dir.join("dock_probe_app.cmd");
        std::fs::write(&comment_cmd, "REM only comment\r\n").unwrap();

        let exist_check_cmd = dir.join("check_installed.cmd");
        std::fs::write(
            &exist_check_cmd,
            format!("if exist \"{}\" echo installed\r\n", probe_exe.display()),
        )
        .unwrap();

        let mut child = std::process::Command::new(&probe_exe)
            .args(["127.0.0.1", "-n", "30"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn probe process");
        let child_pid = child.id();

        let exe_str = probe_exe.to_string_lossy().into_owned();
        let fake_rw = RunningWindow {
            hwnd: HWND(0x12345 as *mut core::ffi::c_void),
            title: "Probe".to_string(),
            exe_path: Some(exe_str.clone()),
            exe_key: normalize_path(&exe_str),
            aumid: None,
            is_minimized: false,
            is_foreground: false,
        };

        let build_item = |pin: &DockPin, show_running: bool| -> DockItem {
            let info = compute_pin_match_info(pin);
            let (matched, exact_hwnds) = if show_running {
                let (mut per_pin, _) = match_pinned_windows(&[info], std::slice::from_ref(&fake_rw));
                let entries = std::mem::take(&mut per_pin[0]);
                let mut ex = HashSet::new();
                let mut ws = Vec::new();
                for e in entries {
                    if e.exact {
                        ex.insert(e.window.hwnd.0 as isize);
                    }
                    ws.push(e.window);
                }
                (ws, ex)
            } else {
                (Vec::new(), HashSet::new())
            };
            DockItem {
                id: format!("pin:{}", normalize_path(&pin.target)),
                label: pin.name.clone(),
                target: Some(pin.target.clone()),
                args: String::new(),
                pinned_index: Some(0),
                windows: matched,
                exact_window_hwnds: exact_hwnds,
                icon: None,
                cur_scale: 1.0,
                target_scale: 1.0,
            }
        };

        // 1. 同目录同名仅注释 .cmd：无论显示运行应用开/关，都不能关闭窗口或进入强杀名单
        let comment_pin = DockPin {
            name: "comment".to_string(),
            target: comment_cmd.to_string_lossy().into_owned(),
            args: String::new(),
            resolved_exe: None,
        };
        for show_running in [true, false] {
            let item = build_item(&comment_pin, show_running);
            assert!(
                item.closable_windows().is_empty(),
                "comment .cmd must not have closable windows (show_running={show_running})"
            );
            let procs = resolve_menu_target_processes(&item);
            assert!(
                !procs.iter().any(|p| p.pid == child_pid),
                "comment .cmd must never include probe pid in kill list (show_running={show_running})"
            );
        }

        // 2. 含 if exist "probe.exe" 的 .cmd：可以匹配展示，但绝对不可关闭窗口、不可进入强杀名单
        let exist_pin = DockPin {
            name: "check".to_string(),
            target: exist_check_cmd.to_string_lossy().into_owned(),
            args: String::new(),
            resolved_exe: Some(exe_str.clone()), // 即使旧配置里曾缓存过 resolved_exe 也必须忽略其 exact 身份
        };
        for show_running in [true, false] {
            let item = build_item(&exist_pin, show_running);
            if show_running {
                assert_eq!(item.windows.len(), 1, "heuristic script may still highlight");
            }
            assert!(
                item.closable_windows().is_empty(),
                "if-exist .cmd must not allow closing windows (show_running={show_running})"
            );
            let procs = resolve_menu_target_processes(&item);
            assert!(
                !procs.iter().any(|p| p.pid == child_pid),
                "if-exist .cmd must never include probe pid in kill list (show_running={show_running})"
            );
        }

        // 3. 对照组：直接固定测试程序自身 -> 无论显示运行应用开/关，均可进入强杀名单；开启时可关闭窗口
        let direct_pin = DockPin {
            name: "probe".to_string(),
            target: exe_str.clone(),
            args: String::new(),
            resolved_exe: Some(exe_str),
        };
        let direct_on = build_item(&direct_pin, true);
        assert_eq!(direct_on.closable_windows().len(), 1);
        assert!(resolve_menu_target_processes(&direct_on)
            .iter()
            .any(|p| p.pid == child_pid));

        let direct_off = build_item(&direct_pin, false);
        assert!(resolve_menu_target_processes(&direct_off)
            .iter()
            .any(|p| p.pid == child_pid));

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dock_copy_path_resolves_local_file_and_store_aumid() {
        let exe_path = std::env::current_exe().unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();

        let local_item = DockItem {
            id: "pin:local".to_string(),
            label: "Local".to_string(),
            target: Some(exe_str.clone()),
            args: String::new(),
            pinned_index: Some(0),
            windows: Vec::new(),
            exact_window_hwnds: std::collections::HashSet::new(),
            icon: None,
            cur_scale: 1.0,
            target_scale: 1.0,
        };
        assert_eq!(resolve_dock_copy_path(&local_item).as_deref(), Some(exe_str.as_str()));

        // 若本机已安装 Windows Terminal（MSIX），`shell:AppsFolder\...` 应能解析出存在的物理 exe 路径
        let store_item = DockItem {
            id: "pin:wt".to_string(),
            label: "WindowsTerminal".to_string(),
            target: Some(r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".to_string()),
            args: String::new(),
            pinned_index: Some(1),
            windows: Vec::new(),
            exact_window_hwnds: std::collections::HashSet::new(),
            icon: None,
            cur_scale: 1.0,
            target_scale: 1.0,
        };
        if let Some(resolved) = resolve_dock_copy_path(&store_item) {
            assert!(
                std::path::Path::new(&resolved).is_file(),
                "resolved store exe should exist on disk: {}",
                resolved
            );
            assert!(
                resolved.to_ascii_lowercase().ends_with("windowsterminal.exe"),
                "unexpected resolved exe: {}",
                resolved
            );
        }
    }
}
