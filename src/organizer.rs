use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::{
    AppConfig, BoxAccent, BoxMode, ClockConfig, DesktopBoxConfig, ShortcutEntry, SortBy, ViewMode,
    MAX_BOXES_COUNT, MAX_BOX_ITEMS_COUNT,
};
use crate::util::{display_name_for_entry, is_unc_path, normalize_path};
use crate::win32::{
    known_public_desktop_dir, natural_cmp, primary_monitor_and_dock_bottom, unscale_i32,
};

pub struct OrganizeReport {
    pub apps: usize,
    pub dirs: usize,
    pub files: usize,
    pub incremental: bool,
}

pub fn user_desktop_dir() -> Option<PathBuf> {
    dirs::desktop_dir()
}

pub fn public_desktop_dir() -> PathBuf {
    if let Some(dir) = known_public_desktop_dir() {
        return dir;
    }
    if let Some(public_root) = std::env::var_os("PUBLIC") {
        let p = PathBuf::from(public_root).join("Desktop");
        if p.is_dir() {
            return p;
        }
    }
    PathBuf::from(r"C:\Users\Public\Desktop")
}

/// 统一获取 `[用户桌面, 公共桌面]` 目录列表（消除 4 处重复构造）
pub fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(u) = user_desktop_dir() {
        dirs.push(u);
    }
    dirs.push(public_desktop_dir());
    dirs
}

pub(crate) fn is_path_directly_in_dirs(path: &Path, dirs: &[PathBuf]) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let parent_norm = normalize_path(&parent.to_string_lossy());
    dirs.iter()
        .any(|d| normalize_path(&d.to_string_lossy()) == parent_norm)
}

/// 判断给定路径是否直接位于当前用户桌面或公共桌面目录中
pub fn is_in_desktop_dirs(path: &Path) -> bool {
    is_path_directly_in_dirs(path, &desktop_dirs())
}

fn is_app_shortcut(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "lnk" | "url" | "exe" | "appref-ms" | "bat" | "cmd"
    )
}

/// 枚举当前桌面（用户桌面 + 公共桌面）全部可见条目，绝不移动任何真实文件
pub fn list_all_desktop_entries_opts(show_dot_files: bool) -> Vec<ShortcutEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for dir in desktop_dirs() {
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                if crate::util::is_ignored_desktop_file_opts(&fname_str, show_dot_files) {
                    continue;
                }
                let target = p.to_string_lossy().to_string();
                let key = normalize_path(&target);
                if seen.insert(key) {
                    let is_dir = p.is_dir();
                    let name = display_name_for_entry(&p, is_dir, &fname_str);
                    out.push(ShortcutEntry { name, target });
                }
            }
        }
    }
    out
}

pub fn list_all_desktop_entries() -> Vec<ShortcutEntry> {
    list_all_desktop_entries_opts(false)
}

/// 列出尚未归属到任何 DesktopGroup 格子且未摆放到桌面空白处的桌面文件（给「桌面未分类」实时收件箱使用）
/// 注：不在内部做多余排序，交由 `DesktopBoxWindow::reload_entries` 按格子实际 `sort_by` 统一排序。
pub fn list_unassigned_desktop_entries(cfg: &AppConfig) -> Vec<ShortcutEntry> {
    list_unassigned_desktop_entries_opts(cfg, false)
}

pub fn list_unassigned_desktop_entries_opts(
    cfg: &AppConfig,
    show_dot_files: bool,
) -> Vec<ShortcutEntry> {
    let mut assigned = HashSet::new();
    for b in &cfg.boxes {
        if matches!(b.mode, BoxMode::DesktopGroup | BoxMode::Shortcuts) {
            for it in &b.items {
                assigned.insert(normalize_path(&it.target));
            }
        }
    }
    for fi in &cfg.free_icons {
        assigned.insert(normalize_path(&fi.target));
    }

    list_all_desktop_entries_opts(show_dot_files)
        .into_iter()
        .filter(|e| !assigned.contains(&normalize_path(&e.target)))
        .collect()
}

fn drive_letter_from_path(path: &Path) -> Option<u8> {
    use std::path::{Component, Prefix};
    match path.components().next()? {
        Component::Prefix(p) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) if d.is_ascii_alphabetic() => {
                Some(d.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_transient_volume_offline_os_error(code: Option<i32>) -> bool {
    matches!(
        code,
        Some(
            21    // ERROR_NOT_READY
            | 53  // ERROR_BAD_NETPATH
            | 55  // ERROR_DEV_NOT_EXIST
            | 64  // ERROR_NETNAME_DELETED
            | 67  // ERROR_BAD_NET_NAME
            | 433 // ERROR_NO_SUCH_DEVICE
            | 1203 // ERROR_NO_NET_OR_BAD_PATH
            | 1222 // ERROR_NO_NETWORK
            | 1231 // ERROR_NETWORK_UNREACHABLE
            | 1232 // ERROR_HOST_UNREACHABLE
        )
    )
}

/// 零阻塞判定目标是否“仍存在”或“所在外部盘符/网络卷当前离线”：
/// - 在线盘符（如 C:\）上被删除的本地文件立即返回 false 并照常清理；
/// - 拔出 U 盘/移动硬盘或断开网络盘（盘符未挂载或返回卷离线错误）返回 true，保留分组归属与自由图标坐标；
/// - 远程 UNC 路径（`\\server\share\...`）不在 UI 主线程同步 `stat`（防离线 NAS 阻塞 5–30s），默认暂留。
pub fn path_entry_exists_or_volume_offline(target: &str) -> bool {
    if is_unc_path(target) {
        return true;
    }
    if let Some(drive) = drive_letter_from_path(Path::new(target)) {
        let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        if mask != 0 {
            let bit = 1u32 << (drive - b'A');
            if (mask & bit) == 0 {
                return true;
            }
        }
    }
    match fs::symlink_metadata(target) {
        Ok(_) => true,
        Err(err) => is_transient_volume_offline_os_error(err.raw_os_error()),
    }
}

/// 带缺失宽限期的死链清理（防 Office/VSCode/PS 原子保存先删后建瞬间把桌面文件踢进「桌面未分类」）：
/// 返回 `(是否实际清理了配置, 是否仍有待复核的宽限期条目)`。
pub fn prune_missing_desktop_group_items_with_grace(
    cfg: &mut AppConfig,
    missing_since: &mut HashMap<String, Instant>,
    now: Instant,
    grace: Duration,
) -> (bool, bool) {
    let mut changed = false;
    let mut still_seen_missing = HashSet::new();

    let mut check_keep = |target: &str| -> bool {
        if crate::config::is_recycle_bin_target(target) {
            return true;
        }
        let norm = normalize_path(target);
        if path_entry_exists_or_volume_offline(target) {
            missing_since.remove(&norm);
            return true;
        }
        if grace.is_zero() {
            missing_since.remove(&norm);
            return false;
        }
        still_seen_missing.insert(norm.clone());
        let first = *missing_since.entry(norm).or_insert(now);
        if now.saturating_duration_since(first) >= grace {
            false
        } else {
            true
        }
    };

    for b in &mut cfg.boxes {
        if b.mode == BoxMode::DesktopGroup {
            let before = b.items.len();
            b.items.retain(|it| check_keep(&it.target));
            if b.items.len() != before {
                changed = true;
            }
        }
        if !b.manual_order.is_empty() {
            let before_mo = b.manual_order.len();
            b.manual_order.retain(|p| check_keep(p));
            if b.manual_order.len() != before_mo {
                changed = true;
            }
        }
    }
    let before_free = cfg.free_icons.len();
    cfg.free_icons.retain(|f| check_keep(&f.target));
    if cfg.free_icons.len() != before_free {
        changed = true;
    }

    missing_since.retain(|k, first| {
        still_seen_missing.contains(k) && now.saturating_duration_since(*first) < grace
    });
    (changed, !missing_since.is_empty())
}

/// 清理已被外部删除或移出桌面的死链（立即模式，供启动一次性校验与单测使用）
pub fn prune_missing_desktop_group_items(cfg: &mut AppConfig) -> bool {
    let mut dummy = HashMap::new();
    prune_missing_desktop_group_items_with_grace(cfg, &mut dummy, Instant::now(), Duration::ZERO).0
}

/// 计算首次一键整理的 4 格布局（DIP）：自动避让顶部桌面时钟区域，窄屏自动 2×2 换行，不压底部 Dock
pub(crate) fn compute_initial_organize_layout(
    screen_w: i32,
    screen_h: i32,
    clock_cfg: &ClockConfig,
) -> [(i32, i32, i32, i32); 4] {
    let sw = screen_w.max(800);
    let sh = screen_h.max(600);
    let margin = 24;
    let gap = 18;
    let safe_bottom = (sh - 110).max(360);

    let clock_rect = if clock_cfg.enabled {
        let cw = clock_cfg.width.max(160).min(sw);
        let ch = clock_cfg.height.max(64).min(sh);
        let cx = clock_cfg
            .x
            .unwrap_or_else(|| (sw - cw) / 2)
            .clamp(0, (sw - cw).max(0));
        let cy = clock_cfg.y.clamp(0, (safe_bottom - ch).max(0));
        Some((cx, cy, cx + cw, cy + ch))
    } else {
        None
    };

    let horiz_overlaps_clock = |x: i32, w: i32| -> Option<(i32, i32)> {
        let (cl, ct, cr, cb) = clock_rect?;
        let pad = 12;
        if x < cr + pad && (x + w) > cl - pad {
            Some((ct, cb))
        } else {
            None
        }
    };

    // 宽屏 4 列排布：左右两侧高展，与时钟水平重叠的中间列自动从时钟下方留白起步（0 交叠）
    let avail_4col = sw - margin * 2 - gap * 3;
    if avail_4col >= 230 * 4 {
        let col_w = (avail_4col / 4).clamp(230, 350);
        let x0 = margin;
        let w0 = (col_w + 16).min(sw - margin - x0);
        let x1 = x0 + w0 + gap;
        let w1 = col_w;
        let x2 = x1 + w1 + gap;
        let w2 = col_w;
        let w3 = col_w;
        let x3 = (sw - w3 - margin).max(x2 + w2 + gap);

        let place_col = |x: i32, w: i32, pref_h: i32| -> (i32, i32, i32, i32) {
            if let Some((ct, cb)) = horiz_overlaps_clock(x, w) {
                let below_y = (cb + 16).max(margin);
                let below_avail = safe_bottom - below_y;
                let above_avail = (ct - 16) - margin;
                if below_avail >= 160 && below_avail >= above_avail {
                    let h = pref_h.min(below_avail).max(160);
                    return (x, below_y, w, h);
                }
                if above_avail >= 160 {
                    let h = pref_h.min(above_avail).max(160);
                    return (x, margin, w, h);
                }
                if below_avail >= above_avail {
                    return (x, below_y.min((safe_bottom - 160).max(margin)), w, 160);
                }
                return (x, margin, w, above_avail.max(120));
            }
            let max_h = (safe_bottom - margin).max(160);
            let h = pref_h.min(max_h).max(160);
            (x, margin, w, h)
        };

        let main_h = (safe_bottom - margin - 24).clamp(300, 440);
        let inbox_h = 280;
        return [
            place_col(x0, w0, main_h),
            place_col(x1, w1, main_h),
            place_col(x2, w2, main_h),
            place_col(x3, w3, inbox_h),
        ];
    }

    // 窄屏自动 2×2 排布：优先避让在时钟下方，若时钟靠底则改为排在时钟上方
    let (top_y, avail_h) = if let Some((_cl, ct, _cr, cb)) = clock_rect {
        let below_y = (cb + 16).max(margin);
        let below_avail = safe_bottom - below_y;
        let above_avail = (ct - 16) - margin;
        if below_avail >= 312 || below_avail >= above_avail {
            (below_y, below_avail)
        } else {
            (margin, above_avail)
        }
    } else {
        (margin, safe_bottom - margin)
    };
    let col_w = ((sw - margin * 2 - gap) / 2).max(210);
    let row_h = ((avail_h - gap) / 2).clamp(120, 280);
    let x_left = margin;
    let x_right = (x_left + col_w + gap).min((sw - col_w - margin).max(margin));
    let y_row2 = top_y + row_h + gap;
    [
        (x_left, top_y, col_w, row_h),
        (x_right, top_y, col_w, row_h),
        (x_left, y_row2, col_w, row_h),
        (x_right, y_row2, col_w, row_h),
    ]
}

/// 零移动增量整理桌面核心逻辑（纯数据层，便于离线回归测试）
pub(crate) fn apply_organize_desktop_incremental(
    cfg: &mut AppConfig,
    all_entries: Vec<ShortcutEntry>,
    screen_w: i32,
    screen_h: i32,
) -> Result<OrganizeReport, String> {
    let was_already_organized = has_organized_boxes(cfg);

    let mut already_placed: HashSet<String> = HashSet::new();
    for b in &cfg.boxes {
        if matches!(b.mode, BoxMode::DesktopGroup | BoxMode::Shortcuts) {
            for it in &b.items {
                already_placed.insert(normalize_path(&it.target));
            }
        }
    }
    for fi in &cfg.free_icons {
        already_placed.insert(normalize_path(&fi.target));
    }

    let mut new_apps = Vec::new();
    let mut new_dirs = Vec::new();
    let mut new_files = Vec::new();

    for entry in all_entries {
        let norm = normalize_path(&entry.target);
        if !already_placed.insert(norm) {
            continue;
        }
        let p = Path::new(&entry.target);
        if p.is_dir() {
            new_dirs.push(entry);
        } else if is_app_shortcut(p) {
            new_apps.push(entry);
        } else {
            new_files.push(entry);
        }
    }

    let sort_fn = |a: &ShortcutEntry, b: &ShortcutEntry| natural_cmp(&a.name, &b.name);
    new_apps.sort_by(sort_fn);
    new_dirs.sort_by(sort_fn);
    new_files.sort_by(sort_fn);

    let report = OrganizeReport {
        apps: new_apps.len(),
        dirs: new_dirs.len(),
        files: new_files.len(),
        incremental: was_already_organized,
    };

    // 预检格子总数上限（在修改 cfg 之前先计算净新增量，防止产生超过 MAX_BOXES_COUNT 的配置）
    let will_keep_box = |b: &DesktopBoxConfig| -> bool {
        if !was_already_organized && (b.id == "box-tools" || b.id == "box-work") {
            if let Some(fp) = &b.folder_path {
                if let Ok(mut rd) = fs::read_dir(fp) {
                    return rd.next().is_some();
                }
            }
            return !b.items.is_empty();
        }
        true
    };
    let surviving_boxes = cfg.boxes.iter().filter(|b| will_keep_box(b)).count();
    let org_ids = ["org-apps", "org-folders", "org-files", "org-inbox"];
    let net_new_org_boxes = org_ids
        .iter()
        .filter(|&&id| !cfg.boxes.iter().any(|b| b.id == id && will_keep_box(b)))
        .count();
    let projected_boxes = surviving_boxes + net_new_org_boxes;
    if projected_boxes > MAX_BOXES_COUNT {
        return Err(format!(
            "一键整理需要新增 {} 个整理格子，格子总数将达到 {} 个（超过上限 {} 个）。\n请先删除至少 {} 个已有格子后再整理。",
            net_new_org_boxes,
            projected_boxes,
            MAX_BOXES_COUNT,
            projected_boxes - MAX_BOXES_COUNT
        ));
    }

    // 预检单个整理格条目上限，避免产生重载后被静默截断的配置
    let check_group_items = |id: &str, title: &str, added: &[ShortcutEntry]| -> Result<(), String> {
        let existing_norms: HashSet<String> = cfg
            .boxes
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.items.iter().map(|it| normalize_path(&it.target)).collect())
            .unwrap_or_default();
        let net_new = added
            .iter()
            .filter(|it| !existing_norms.contains(&normalize_path(&it.target)))
            .count();
        let total = existing_norms.len() + net_new;
        if total > MAX_BOX_ITEMS_COUNT {
            return Err(format!(
                "整理格子「{}」条目数将达到 {} 个（超过上限 {} 个），已取消整理并保留原布局。",
                title, total, MAX_BOX_ITEMS_COUNT
            ));
        }
        Ok(())
    };
    check_group_items("org-apps", "应用程序", &new_apps)?;
    check_group_items("org-folders", "文件夹", &new_dirs)?;
    check_group_items("org-files", "文档与文件", &new_files)?;

    // 仅在首次整理时清理默认空示范格子
    if !was_already_organized {
        cfg.boxes.retain(will_keep_box);
    }

    let rects = compute_initial_organize_layout(screen_w, screen_h, &cfg.clock);
    let specs = [
        (
            "org-apps",
            "应用程序",
            BoxMode::DesktopGroup,
            ViewMode::Grid,
            BoxAccent::Blue,
            new_apps,
            rects[0],
        ),
        (
            "org-folders",
            "文件夹",
            BoxMode::DesktopGroup,
            ViewMode::Grid,
            BoxAccent::Amber,
            new_dirs,
            rects[1],
        ),
        (
            "org-files",
            "文档与文件",
            BoxMode::DesktopGroup,
            ViewMode::List,
            BoxAccent::Emerald,
            new_files,
            rects[2],
        ),
        (
            "org-inbox",
            "桌面未分类",
            BoxMode::DesktopInbox,
            ViewMode::Grid,
            BoxAccent::Violet,
            Vec::new(),
            rects[3],
        ),
    ];

    for (id, title, mode, view_mode, accent, added_items, (x, y, width, height)) in specs {
        if let Some(existing) = cfg.boxes.iter_mut().find(|b| b.id == id) {
            if mode == BoxMode::DesktopGroup {
                for item in added_items {
                    let norm = normalize_path(&item.target);
                    if !existing
                        .items
                        .iter()
                        .any(|it| normalize_path(&it.target) == norm)
                    {
                        existing.items.push(item);
                    }
                }
            }
        } else {
            cfg.boxes.push(DesktopBoxConfig {
                id: id.to_string(),
                title: title.to_string(),
                mode,
                view_mode,
                accent,
                folder_path: None,
                extra_items: Vec::new(),
                items: added_items,
                x,
                y,
                width,
                height,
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
            });
        }
    }

    Ok(report)
}

/// 零移动一键整理桌面：文件路径 100% 保持在 Desktop 不变，增量整理保留已有布局与顺序，失败时自动回退内存状态
pub fn organize_desktop_virtual(cfg: &mut AppConfig, dpi: f32) -> Result<OrganizeReport, String> {
    let backup = cfg.clone();
    prune_missing_desktop_group_items(cfg);
    let all = list_all_desktop_entries();
    let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
    let screen_w = unscale_i32(rc_mon.right - rc_mon.left, dpi).max(800);
    // 使用真实可用底边（已扣除任务栏）计算初始网格高度，避免大任务栏/Dock 压盖整理格底边
    let screen_h = unscale_i32(safe_bottom - rc_mon.top, dpi).max(600);

    let report = match apply_organize_desktop_incremental(cfg, all, screen_w, screen_h) {
        Ok(r) => r,
        Err(e) => {
            *cfg = backup;
            return Err(e);
        }
    };
    if let Err(e) = cfg.save() {
        *cfg = backup;
        return Err(e);
    }
    Ok(report)
}

/// 清除一键整理生成的 4 个虚拟桌面分组面板（保留用户自建的自由图标与自定义分组，不触碰磁盘真实文件）
pub fn clear_organized_boxes(cfg: &mut AppConfig) {
    cfg.boxes.retain(|b| {
        !matches!(
            b.id.as_str(),
            "org-apps" | "org-folders" | "org-files" | "org-inbox"
        )
    });
}

pub fn has_organized_boxes(cfg: &AppConfig) -> bool {
    cfg.boxes.iter().any(|b| {
        matches!(
            b.id.as_str(),
            "org-apps" | "org-folders" | "org-files" | "org-inbox"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FreeIconConfig;

    #[test]
    fn public_desktop_dir_resolves_dynamically_via_known_folder() {
        let dir = public_desktop_dir();
        assert!(dir.is_dir(), "公共桌面目录应动态解析并存在: {:?}", dir);
    }

    #[test]
    fn free_icons_are_excluded_from_unassigned_and_pruned_when_missing() {
        let mut cfg = AppConfig::default();
        cfg.boxes.clear();
        cfg.free_icons.push(FreeIconConfig {
            id: "free-1".to_string(),
            target: r"C:\definitely_nonexistent_rust_desk_test_file.xyz".to_string(),
            x: 100,
            y: 100,
        });
        assert!(prune_missing_desktop_group_items(&mut cfg));
        assert!(cfg.free_icons.is_empty());
    }

    #[test]
    fn offline_drive_entries_are_preserved_while_deleted_local_files_are_pruned() {
        let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        let Some(offline_drive) = (b'D'..=b'Z').find(|&d| (mask & (1u32 << (d - b'A'))) == 0) else {
            return;
        };
        let offline_path = format!(r"{}:\USB_Backup\report.pdf", offline_drive as char);
        let mut cfg = AppConfig::default();
        cfg.boxes.clear();
        cfg.free_icons.push(FreeIconConfig {
            id: "free-offline".to_string(),
            target: offline_path.clone(),
            x: 220,
            y: 180,
        });
        cfg.free_icons.push(FreeIconConfig {
            id: "free-deleted-local".to_string(),
            target: r"C:\definitely_nonexistent_cleardesk_local_file.xyz".to_string(),
            x: 320,
            y: 180,
        });
        assert!(prune_missing_desktop_group_items(&mut cfg));
        assert_eq!(cfg.free_icons.len(), 1);
        assert_eq!(cfg.free_icons[0].target, offline_path);
    }

    #[test]
    fn prune_also_removes_dead_manual_order_entries() {
        let mut cfg = AppConfig::default();
        cfg.boxes[0].manual_order = vec![
            r"c:\definitely_missing_rust_desk_mo.txt".to_string(),
        ];
        assert!(prune_missing_desktop_group_items(&mut cfg));
        assert!(cfg.boxes[0].manual_order.is_empty());
    }

    #[test]
    fn repeated_organize_is_incremental_preserves_custom_groups_free_icons_and_manual_order() {
        let mut cfg = AppConfig::default();
        cfg.boxes.clear();

        cfg.boxes.push(DesktopBoxConfig {
            id: "custom-1".to_string(),
            title: "我的工作".to_string(),
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: vec![ShortcutEntry {
                name: "Work".to_string(),
                target: r"C:\Users\demo\Desktop\Work.lnk".to_string(),
            }],
            x: 10,
            y: 10,
            width: 260,
            height: 200,
            collapsed: false,
            icon_size: 36.0,
            opacity: 40,
            sort_by: SortBy::Manual,
            sort_ascending: true,
            folders_first: true,
            manual_order: Vec::new(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        });
        cfg.boxes.push(DesktopBoxConfig {
            id: "org-apps".to_string(),
            title: "应用程序".to_string(),
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: vec![
                ShortcutEntry {
                    name: "ZApp".to_string(),
                    target: r"C:\Users\demo\Desktop\ZApp.lnk".to_string(),
                },
                ShortcutEntry {
                    name: "AApp".to_string(),
                    target: r"C:\Users\demo\Desktop\AApp.lnk".to_string(),
                },
            ],
            x: 24,
            y: 24,
            width: 300,
            height: 300,
            collapsed: true,
            icon_size: 36.0,
            opacity: 40,
            sort_by: SortBy::Manual,
            sort_ascending: true,
            folders_first: true,
            manual_order: Vec::new(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        });
        cfg.free_icons.push(FreeIconConfig {
            id: "free-1".to_string(),
            target: r"C:\Users\demo\Desktop\Free.lnk".to_string(),
            x: 500,
            y: 300,
        });

        let desktop_entries = vec![
            ShortcutEntry {
                name: "Work".to_string(),
                target: r"C:\Users\demo\Desktop\Work.lnk".to_string(),
            },
            ShortcutEntry {
                name: "ZApp".to_string(),
                target: r"C:\Users\demo\Desktop\ZApp.lnk".to_string(),
            },
            ShortcutEntry {
                name: "AApp".to_string(),
                target: r"C:\Users\demo\Desktop\AApp.lnk".to_string(),
            },
            ShortcutEntry {
                name: "Free".to_string(),
                target: r"C:\Users\demo\Desktop\Free.lnk".to_string(),
            },
            ShortcutEntry {
                name: "BrandNew".to_string(),
                target: r"C:\Users\demo\Desktop\BrandNew.lnk".to_string(),
            },
        ];

        let r1 =
            apply_organize_desktop_incremental(&mut cfg, desktop_entries.clone(), 1536, 960).unwrap();
        assert!(r1.incremental);
        assert_eq!(r1.apps, 1);
        let org_apps = cfg.boxes.iter().find(|b| b.id == "org-apps").unwrap();
        assert!(org_apps.collapsed);
        assert_eq!(org_apps.sort_by, SortBy::Manual);
        let names: Vec<&str> = org_apps.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["ZApp", "AApp", "BrandNew"]);

        let r2 = apply_organize_desktop_incremental(&mut cfg, desktop_entries, 1536, 960).unwrap();
        assert_eq!(r2.apps + r2.dirs + r2.files, 0);
        let org_apps2 = cfg.boxes.iter().find(|b| b.id == "org-apps").unwrap();
        let names2: Vec<&str> = org_apps2.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names2, vec!["ZApp", "AApp", "BrandNew"]);
    }

    #[test]
    fn shortcuts_box_entries_count_as_assigned_during_organize() {
        let mut cfg = AppConfig {
            boxes: vec![DesktopBoxConfig {
                id: "box-short".to_string(),
                title: "小工具".to_string(),
                mode: BoxMode::Shortcuts,
                view_mode: ViewMode::Grid,
                accent: BoxAccent::Violet,
                folder_path: None,
                extra_items: Vec::new(),
                items: vec![ShortcutEntry {
                    name: "Tool".to_string(),
                    target: r"C:\Users\demo\Desktop\Tool.lnk".to_string(),
                }],
                x: 24,
                y: 24,
                width: 240,
                height: 200,
                collapsed: false,
                icon_size: 36.0,
                opacity: 40,
                sort_by: SortBy::Manual,
                sort_ascending: true,
                folders_first: true,
                manual_order: Vec::new(),
                show_type_badge: false,
                show_item_count: false,
                show_extensions: false,
                show_dot_files: false,
            }],
            ..AppConfig::default()
        };
        let entries = vec![
            ShortcutEntry {
                name: "Tool".to_string(),
                target: r"C:\Users\demo\Desktop\Tool.lnk".to_string(),
            },
            ShortcutEntry {
                name: "Other".to_string(),
                target: r"C:\Users\demo\Desktop\Other.lnk".to_string(),
            },
        ];
        let report = apply_organize_desktop_incremental(&mut cfg, entries, 1536, 960).unwrap();
        assert_eq!(report.apps, 1);
        let org_apps = cfg.boxes.iter().find(|b| b.id == "org-apps").unwrap();
        let names: Vec<&str> = org_apps.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Other"]);
    }

    #[test]
    fn organize_enforces_box_capacity_boundary_60_vs_64() {
        let mk_custom_box = |i: usize| DesktopBoxConfig {
            id: format!("custom-{}", i),
            title: format!("格子 {}", i),
            mode: BoxMode::Shortcuts,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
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

        // 已有 60 个自定义格子：整理补建 4 个正好等于 MAX_BOXES_COUNT (64)，允许通过
        let mut cfg_60 = AppConfig {
            boxes: (0..60).map(mk_custom_box).collect(),
            ..AppConfig::default()
        };
        let ok = apply_organize_desktop_incremental(&mut cfg_60, Vec::new(), 1536, 960);
        assert!(ok.is_ok());
        assert_eq!(cfg_60.boxes.len(), MAX_BOXES_COUNT);

        // 已有 64 个自定义格子：整理会达到 68 个，必须提前拒绝且保持原 64 个不变
        let mut cfg_64 = AppConfig {
            boxes: (0..64).map(mk_custom_box).collect(),
            ..AppConfig::default()
        };
        let err = apply_organize_desktop_incremental(&mut cfg_64, Vec::new(), 1536, 960);
        assert!(err.is_err());
        assert_eq!(cfg_64.boxes.len(), MAX_BOXES_COUNT);
    }

    #[test]
    fn initial_organize_layout_avoids_clock_overlap_on_hidpi_and_standard_screens() {
        let clock = ClockConfig::default();
        for &(sw, sh) in &[(1536, 960), (1920, 1080), (1280, 720), (1024, 768)] {
            let rects = compute_initial_organize_layout(sw, sh, &clock);
            let cx = (sw - clock.width) / 2;
            let cy = clock.y;
            let cr = cx + clock.width;
            let cb = cy + clock.height;

            for (idx, &(x, y, w, h)) in rects.iter().enumerate() {
                let ix = (x + w).min(cr) - x.max(cx);
                let iy = (y + h).min(cb) - y.max(cy);
                let overlap = if ix > 0 && iy > 0 { ix * iy } else { 0 };
                assert_eq!(
                    overlap, 0,
                    "屏幕 {}x{} 上第 {} 个格子 ({},{},{},{}) 不得与默认时钟 ({},{},{},{}) 重叠",
                    sw, sh, idx, x, y, w, h, cx, cy, cr, cb
                );
                assert!(x >= 0 && x + w <= sw, "格子超出屏幕左右边界");
            }
        }

        // 时钟位于屏幕底部（y=740）时，格子的最终矩形也应改排到时钟上方，绝不交叠
        let bottom_clock = ClockConfig {
            y: 740,
            ..ClockConfig::default()
        };
        let rects = compute_initial_organize_layout(1536, 960, &bottom_clock);
        let cx = (1536 - bottom_clock.width) / 2;
        let cy = bottom_clock.y;
        let cr = cx + bottom_clock.width;
        let cb = cy + bottom_clock.height;
        for (idx, &(x, y, w, h)) in rects.iter().enumerate() {
            let ix = (x + w).min(cr) - x.max(cx);
            let iy = (y + h).min(cb) - y.max(cy);
            let overlap = if ix > 0 && iy > 0 { ix * iy } else { 0 };
            assert_eq!(
                overlap, 0,
                "底部时钟场景下第 {} 个格子 ({},{},{},{}) 不得与时钟 ({},{},{},{}) 重叠",
                idx, x, y, w, h, cx, cy, cr, cb
            );
        }
    }

    #[test]
    fn clear_organized_boxes_preserves_free_icons_and_custom_boxes() {
        let mut cfg = AppConfig::default();
        cfg.boxes.push(DesktopBoxConfig {
            id: "org-apps".to_string(),
            title: "应用程序".to_string(),
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
            x: 20,
            y: 20,
            width: 300,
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
        });
        cfg.boxes.push(DesktopBoxConfig {
            id: "custom-1".to_string(),
            title: "自定义分组".to_string(),
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Amber,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
            x: 340,
            y: 20,
            width: 300,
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
        });
        cfg.free_icons.push(crate::config::FreeIconConfig {
            id: "free-keep".to_string(),
            target: r"C:\Users\demo\Desktop\keep.txt".to_string(),
            x: 100,
            y: 200,
        });

        clear_organized_boxes(&mut cfg);
        assert!(!cfg.boxes.iter().any(|b| b.id == "org-apps"));
        assert!(cfg.boxes.iter().any(|b| b.id == "custom-1"));
        assert_eq!(cfg.free_icons.len(), 1, "清除整理分组默认必须保留自由图标");
        assert_eq!(cfg.free_icons[0].id, "free-keep");
    }

    #[test]
    fn prune_missing_with_grace_protects_atomic_save_and_prunes_after_expiry() {
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("cleardesk_grace_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let temp_file = dir.join("atomic_doc.txt");
        let missing_path = temp_file.to_string_lossy().to_string();

        let mut cfg = AppConfig::default();
        cfg.boxes = vec![DesktopBoxConfig {
            id: "grp-1".to_string(),
            title: "文档".to_string(),
            mode: BoxMode::DesktopGroup,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: vec![ShortcutEntry {
                name: "atomic_doc".to_string(),
                target: missing_path.clone(),
            }],
            x: 20,
            y: 20,
            width: 300,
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
        }];

        let mut missing_since = HashMap::new();
        let t0 = Instant::now();
        let grace = Duration::from_secs(4);

        // 首次检测到缺失：进入宽限期，不清理
        let (pruned0, pending0) =
            prune_missing_desktop_group_items_with_grace(&mut cfg, &mut missing_since, t0, grace);
        assert!(!pruned0);
        assert!(pending0);
        assert_eq!(cfg.boxes[0].items.len(), 1);

        // 2 秒后模拟原子保存重新落盘：宽限期取消，条目完好保留
        fs::write(&temp_file, b"saved").unwrap();
        let (pruned1, pending1) = prune_missing_desktop_group_items_with_grace(
            &mut cfg,
            &mut missing_since,
            t0 + Duration::from_secs(2),
            grace,
        );
        assert!(!pruned1);
        assert!(!pending1);
        assert!(missing_since.is_empty());

        // 真正删除并超过宽限期：必须清理
        fs::remove_file(&temp_file).unwrap();
        let t_del = t0 + Duration::from_secs(10);
        let (pruned2, pending2) =
            prune_missing_desktop_group_items_with_grace(&mut cfg, &mut missing_since, t_del, grace);
        assert!(!pruned2 && pending2);
        let (pruned3, pending3) = prune_missing_desktop_group_items_with_grace(
            &mut cfg,
            &mut missing_since,
            t_del + Duration::from_secs(5),
            grace,
        );
        assert!(pruned3 && !pending3);
        assert!(cfg.boxes[0].items.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_missing_never_removes_recycle_bin_icon() {
        let mut cfg = AppConfig::default();
        cfg.free_icons.push(crate::config::FreeIconConfig {
            id: crate::config::RECYCLE_BIN_ICON_ID.to_string(),
            target: crate::config::RECYCLE_BIN_TARGET.to_string(),
            x: 16,
            y: 800,
        });
        assert!(!prune_missing_desktop_group_items(&mut cfg));
        assert_eq!(cfg.free_icons.len(), 1);
    }
}
