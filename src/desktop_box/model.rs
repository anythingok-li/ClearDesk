use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use crate::config::{AppConfig, BoxMode, DesktopBoxConfig, ShortcutEntry, SortBy, ViewMode};
use crate::util::{
    display_name_for_entry, display_name_for_entry_opts, file_type_label, normalize_path,
};
use crate::win32::natural_cmp;

#[derive(Clone)]
pub struct BoxEntry {
    pub name: String,
    pub target: String,
    pub norm_target: String,
    pub is_dir: bool,
    pub type_label: String,
    pub ext_lower: String,
    pub file_size: u64,
    pub modified_ns: u128,
    pub created_ns: u128,
}

impl BoxEntry {
    pub fn from_path(target: String, name_override: Option<String>) -> Self {
        Self::from_path_opts(target, name_override, false)
    }

    pub fn from_path_opts(
        target: String,
        name_override: Option<String>,
        show_extensions: bool,
    ) -> Self {
        let p = Path::new(&target);
        // 单次 fs::metadata 同时获取目录标志与大小/时间戳，避免先 p.is_dir() 再 metadata() 的双次 syscall
        let (is_dir, file_size, modified_ns, created_ns) = file_meta_and_dir_info(p);
        let norm_target = normalize_path(&target);
        let ext_lower = if is_dir {
            String::new()
        } else {
            p.extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase()
        };
        let name = name_override
            .unwrap_or_else(|| display_name_for_entry_opts(p, is_dir, &target, show_extensions));
        let type_label = file_type_label(&target, is_dir);
        Self {
            name,
            target,
            norm_target,
            is_dir,
            type_label,
            ext_lower,
            file_size,
            modified_ns,
            created_ns,
        }
    }
}

pub fn file_meta_and_dir_info(path: &Path) -> (bool, u64, u128, u128) {
    let Ok(meta) = fs::metadata(path) else {
        return (false, 0, 0, 0);
    };
    let is_dir = meta.is_dir();
    let to_ns = |res: std::io::Result<std::time::SystemTime>| -> u128 {
        res.ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    };
    let size = if is_dir { 0 } else { meta.len() };
    (is_dir, size, to_ns(meta.modified()), to_ns(meta.created()))
}

pub fn sort_box_entries(entries: &mut [BoxEntry], cfg: &DesktopBoxConfig) {
    let dir_first = |a: &BoxEntry, b: &BoxEntry| {
        if cfg.folders_first {
            b.is_dir.cmp(&a.is_dir)
        } else {
            std::cmp::Ordering::Equal
        }
    };

    match cfg.sort_by {
        SortBy::Manual => {
            if matches!(cfg.mode, BoxMode::Folder | BoxMode::DesktopInbox) {
                let order_map: HashMap<&str, usize> = cfg
                    .manual_order
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.as_str(), i))
                    .collect();
                entries.sort_by(|a, b| {
                    match (
                        order_map.get(a.norm_target.as_str()),
                        order_map.get(b.norm_target.as_str()),
                    ) {
                        (Some(ia), Some(ib)) => ia.cmp(ib),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => {
                            dir_first(a, b).then_with(|| natural_cmp(&a.name, &b.name))
                        }
                    }
                });
            }
        }
        SortBy::Name => {
            entries.sort_by(|a, b| {
                let ord = natural_cmp(&a.name, &b.name);
                let ord = if cfg.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir_first(a, b).then(ord)
            });
        }
        SortBy::ModifiedTime => {
            entries.sort_by(|a, b| {
                let ord = a.modified_ns.cmp(&b.modified_ns);
                let ord = if cfg.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir_first(a, b)
                    .then(ord)
                    .then_with(|| natural_cmp(&a.name, &b.name))
            });
        }
        SortBy::CreatedTime => {
            entries.sort_by(|a, b| {
                let ord = a.created_ns.cmp(&b.created_ns);
                let ord = if cfg.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir_first(a, b)
                    .then(ord)
                    .then_with(|| natural_cmp(&a.name, &b.name))
            });
        }
        SortBy::FileType => {
            entries.sort_by(|a, b| {
                let ord = a.ext_lower.cmp(&b.ext_lower);
                let ord = if cfg.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir_first(a, b)
                    .then(ord)
                    .then_with(|| natural_cmp(&a.name, &b.name))
            });
        }
        SortBy::FileSize => {
            entries.sort_by(|a, b| {
                let ord = a.file_size.cmp(&b.file_size);
                let ord = if cfg.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir_first(a, b)
                    .then(ord)
                    .then_with(|| natural_cmp(&a.name, &b.name))
            });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DropInsertSlot {
    pub insert_idx: usize,
    pub anchor_idx: Option<usize>,
    pub after_anchor: bool,
}

pub fn compute_drop_insert_slot_from_rects(
    item_rects: &[D2D_RECT_F],
    x: f32,
    y: f32,
    view_mode: ViewMode,
) -> DropInsertSlot {
    if item_rects.is_empty() {
        return DropInsertSlot {
            insert_idx: 0,
            anchor_idx: None,
            after_anchor: false,
        };
    }

    match view_mode {
        ViewMode::List => {
            for (i, r) in item_rects.iter().enumerate() {
                let cy = (r.top + r.bottom) * 0.5;
                if y < cy {
                    return DropInsertSlot {
                        insert_idx: i,
                        anchor_idx: Some(i),
                        after_anchor: false,
                    };
                }
            }
            let last = item_rects.len() - 1;
            DropInsertSlot {
                insert_idx: item_rects.len(),
                anchor_idx: Some(last),
                after_anchor: true,
            }
        }
        ViewMode::Grid => {
            let mut rows: Vec<(usize, usize, f32, f32)> = Vec::new();
            let mut start = 0usize;
            while start < item_rects.len() {
                let r0 = item_rects[start];
                let mut end = start + 1;
                let mut row_top = r0.top;
                let mut row_bottom = r0.bottom;
                while end < item_rects.len() && (item_rects[end].top - r0.top).abs() < 4.0 {
                    row_top = row_top.min(item_rects[end].top);
                    row_bottom = row_bottom.max(item_rects[end].bottom);
                    end += 1;
                }
                rows.push((start, end, row_top, row_bottom));
                start = end;
            }

            if y < rows[0].2 {
                return DropInsertSlot {
                    insert_idx: 0,
                    anchor_idx: Some(0),
                    after_anchor: false,
                };
            }
            if let Some(&(_, _, _, last_bottom)) = rows.last() {
                if y > last_bottom {
                    let last = item_rects.len() - 1;
                    return DropInsertSlot {
                        insert_idx: item_rects.len(),
                        anchor_idx: Some(last),
                        after_anchor: true,
                    };
                }
            }

            let mut target_row = rows[0];
            let mut best_dy = f32::MAX;
            for row in rows {
                if y >= row.2 && y <= row.3 {
                    target_row = row;
                    break;
                }
                let cy = (row.2 + row.3) * 0.5;
                let dy = (cy - y).abs();
                if dy < best_dy {
                    best_dy = dy;
                    target_row = row;
                }
            }

            let (row_start, row_end, _, _) = target_row;
            for (offset, r) in item_rects[row_start..row_end].iter().enumerate() {
                let i = row_start + offset;
                let cx = (r.left + r.right) * 0.5;
                if x < cx {
                    return DropInsertSlot {
                        insert_idx: i,
                        anchor_idx: Some(i),
                        after_anchor: false,
                    };
                }
            }

            let last_in_row = row_end - 1;
            DropInsertSlot {
                insert_idx: row_end,
                anchor_idx: Some(last_in_row),
                after_anchor: true,
            }
        }
    }
}

pub fn insert_shortcut_entries_at(
    items: &mut Vec<ShortcutEntry>,
    new_items: Vec<ShortcutEntry>,
    insert_idx: usize,
) -> bool {
    if new_items.is_empty() {
        return false;
    }
    let mut cur_idx = insert_idx.min(items.len());
    for entry in new_items {
        let norm = normalize_path(&entry.target);
        if let Some(old_pos) = items
            .iter()
            .position(|it| normalize_path(&it.target) == norm)
        {
            items.remove(old_pos);
            if old_pos < cur_idx {
                cur_idx = cur_idx.saturating_sub(1);
            }
        }
        let pos = cur_idx.min(items.len());
        items.insert(pos, entry);
        cur_idx = pos + 1;
    }
    true
}

pub fn insert_manual_order_at(
    manual_order: &mut Vec<String>,
    new_norms: Vec<String>,
    insert_idx: usize,
) -> bool {
    if new_norms.is_empty() {
        return false;
    }
    let mut cur_idx = insert_idx.min(manual_order.len());
    for norm in new_norms {
        if let Some(old_pos) = manual_order.iter().position(|s| *s == norm) {
            manual_order.remove(old_pos);
            if old_pos < cur_idx {
                cur_idx = cur_idx.saturating_sub(1);
            }
        }
        let pos = cur_idx.min(manual_order.len());
        manual_order.insert(pos, norm);
        cur_idx = pos + 1;
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
pub enum PastePlan {
    VirtualDesktopMove {
        virtual_desktop_sources: Vec<String>,
        external_sources: Vec<String>,
    },
    DiskCopyOrMove {
        sources: Vec<String>,
        is_cut: bool,
    },
}

pub fn collect_tracked_virtual_norms(cfg: &AppConfig) -> HashSet<String> {
    let mut set = HashSet::new();
    for b in &cfg.boxes {
        if b.mode == BoxMode::DesktopGroup {
            for it in &b.items {
                set.insert(normalize_path(&it.target));
            }
        }
    }
    for fi in &cfg.free_icons {
        set.insert(normalize_path(&fi.target));
    }
    set
}

pub fn plan_box_paste(
    box_mode: BoxMode,
    sources: &[String],
    is_cut: bool,
    desktop_dirs: &[PathBuf],
    tracked_virtual_norms: &HashSet<String>,
) -> PastePlan {
    if is_cut && matches!(box_mode, BoxMode::DesktopGroup | BoxMode::DesktopInbox) {
        let mut virtual_desktop_sources = Vec::new();
        let mut external_sources = Vec::new();
        for s in sources {
            let in_desktop = crate::organizer::is_path_directly_in_dirs(Path::new(s), desktop_dirs);
            let tracked_virtual = tracked_virtual_norms.contains(&normalize_path(s));
            if in_desktop {
                virtual_desktop_sources.push(s.clone());
            } else if tracked_virtual {
                if box_mode == BoxMode::DesktopGroup {
                    virtual_desktop_sources.push(s.clone());
                }
            } else {
                external_sources.push(s.clone());
            }
        }
        return PastePlan::VirtualDesktopMove {
            virtual_desktop_sources,
            external_sources,
        };
    }
    PastePlan::DiskCopyOrMove {
        sources: sources.to_vec(),
        is_cut,
    }
}

fn path_component_eq_ignore_case(
    a: std::path::Component<'_>,
    b: std::path::Component<'_>,
) -> bool {
    a.as_os_str().to_string_lossy().to_lowercase()
        == b.as_os_str().to_string_lossy().to_lowercase()
}

pub fn remap_renamed_path(
    raw: &str,
    old_path: &Path,
    new_path: &Path,
    is_dir: bool,
) -> Option<(String, bool)> {
    let raw_trimmed = raw.trim().trim_matches('"');
    if raw_trimmed.is_empty() {
        return None;
    }
    let old_norm = normalize_path(&old_path.to_string_lossy());
    let raw_norm = normalize_path(raw_trimmed);
    if raw_norm == old_norm {
        return Some((new_path.to_string_lossy().to_string(), true));
    }
    if !is_dir {
        return None;
    }
    let raw_unified = raw_trimmed.replace('/', "\\");
    let old_unified = old_path.to_string_lossy().replace('/', "\\");
    let raw_comps: Vec<_> = Path::new(&raw_unified).components().collect();
    let old_comps: Vec<_> = Path::new(&old_unified).components().collect();
    if old_comps.is_empty() || raw_comps.len() <= old_comps.len() {
        return None;
    }
    for (rc, oc) in raw_comps.iter().zip(old_comps.iter()) {
        if !path_component_eq_ignore_case(*rc, *oc) {
            return None;
        }
    }
    let mut rebuilt = new_path.to_path_buf();
    for rest in &raw_comps[old_comps.len()..] {
        rebuilt.push(rest.as_os_str());
    }
    Some((rebuilt.to_string_lossy().to_string(), false))
}

pub fn rewrite_config_paths_after_rename(
    cfg: &mut AppConfig,
    old_path: &Path,
    new_path: &Path,
    is_dir: bool,
) {
    let new_str = new_path.to_string_lossy().to_string();
    let new_display = display_name_for_entry(new_path, is_dir, &new_str);

    for b in &mut cfg.boxes {
        if let Some(ref mut fp) = b.folder_path {
            if let Some((updated, _)) = remap_renamed_path(fp, old_path, new_path, is_dir) {
                *fp = updated;
            }
        }
        for it in &mut b.items {
            if let Some((updated, exact)) =
                remap_renamed_path(&it.target, old_path, new_path, is_dir)
            {
                it.target = updated;
                if exact {
                    it.name = new_display.clone();
                }
            }
        }
        for mo in &mut b.manual_order {
            if let Some((updated, _)) = remap_renamed_path(mo, old_path, new_path, is_dir) {
                *mo = normalize_path(&updated);
            }
        }
    }

    for p in &mut cfg.dock.pinned {
        if let Some((updated, exact)) = remap_renamed_path(&p.target, old_path, new_path, is_dir) {
            p.target = updated;
            if exact {
                p.name = new_display.clone();
            }
        }
        if let Some(ref mut resolved) = p.resolved_exe {
            if let Some((updated, _)) = remap_renamed_path(resolved, old_path, new_path, is_dir) {
                *resolved = updated;
            }
        }
    }

    for fi in &mut cfg.free_icons {
        if let Some((updated, _)) = remap_renamed_path(&fi.target, old_path, new_path, is_dir) {
            fi.target = updated;
        }
    }
}

/// 零堆分配选中索引解析（直接比对预计算的 `entry.norm_target`）
pub fn resolve_selected_index(
    entries: &[BoxEntry],
    selected_target: &Option<String>,
) -> Option<usize> {
    let target_norm = selected_target.as_deref()?;
    entries.iter().position(|e| e.norm_target == target_norm)
}

/// 按当前展示顺序返回所有已选中项的下标（忽略已消失条目）
pub fn resolve_selected_indices(
    entries: &[BoxEntry],
    selected_targets: &HashSet<String>,
) -> Vec<usize> {
    if selected_targets.is_empty() {
        return Vec::new();
    }
    entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| selected_targets.contains(&e.norm_target).then_some(i))
        .collect()
}

/// Shift+点击 区间选择（从 anchor 到 hit_idx 的闭区间；若 anchor 失效则仅选 hit_idx）
pub fn compute_shift_range_selection(
    entries: &[BoxEntry],
    anchor_norm: Option<&str>,
    hit_idx: usize,
) -> HashSet<String> {
    let mut out = HashSet::new();
    if hit_idx >= entries.len() {
        return out;
    }
    let anchor_idx = anchor_norm
        .and_then(|an| entries.iter().position(|e| e.norm_target == an))
        .unwrap_or(hit_idx);
    let (lo, hi) = if anchor_idx <= hit_idx {
        (anchor_idx, hit_idx)
    } else {
        (hit_idx, anchor_idx)
    };
    for e in &entries[lo..=hi] {
        out.insert(e.norm_target.clone());
    }
    out
}

/// 根据框选起止点规范化矩形（自动处理向左上/左下/右上拖拉）
pub fn compute_marquee_rect(x0: f32, y0: f32, x1: f32, y1: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x0.min(x1),
        top: y0.min(y1),
        right: x0.max(x1),
        bottom: y0.max(y1),
    }
}

/// 框选矩形与内容视口内的条目包围盒做 AABB 相交检测（保留给现有单测）
#[allow(dead_code)]
pub fn hit_test_marquee_indices(
    item_rects: &[D2D_RECT_F],
    sel_rect: D2D_RECT_F,
    content_top: f32,
    content_bottom: f32,
) -> Vec<usize> {
    let clamped_top = sel_rect.top.max(content_top);
    let clamped_bottom = sel_rect.bottom.min(content_bottom);
    if sel_rect.right <= sel_rect.left || clamped_bottom <= clamped_top {
        return Vec::new();
    }
    item_rects
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let visible_top = r.top.max(content_top);
            let visible_bottom = r.bottom.min(content_bottom);
            let intersects = visible_bottom > visible_top
                && r.right > sel_rect.left
                && r.left < sel_rect.right
                && visible_bottom > clamped_top
                && visible_top < clamped_bottom;
            intersects.then_some(i)
        })
        .collect()
}

/// 内容坐标系的跨视口框选相交检测：
/// 将所有条目的视口矩形平移回内容坐标 (`+ scroll_y`) 后与内容系框选矩形求交，
/// 避免边向下框选边自动滚动时滚出顶部的条目丢失选中。
pub fn hit_test_marquee_content_indices(
    item_rects: &[D2D_RECT_F],
    scroll_y: f32,
    sel_content_rect: D2D_RECT_F,
) -> Vec<usize> {
    if sel_content_rect.right <= sel_content_rect.left
        || sel_content_rect.bottom <= sel_content_rect.top
    {
        return Vec::new();
    }
    item_rects
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let item_top = r.top + scroll_y;
            let item_bottom = r.bottom + scroll_y;
            let intersects = r.right > sel_content_rect.left
                && r.left < sel_content_rect.right
                && item_bottom > sel_content_rect.top
                && item_top < sel_content_rect.bottom;
            intersects.then_some(i)
        })
        .collect()
}

/// 将 `moving_norms` 中的全部条目作为一个整体移至 `target_idx` 位置，保持它们之间的相对顺序不变。
/// 若实际顺序发生改变则返回 `true`。
pub fn reorder_group_preserving_relative_order(
    entries: &mut Vec<BoxEntry>,
    moving_norms: &HashSet<String>,
    target_idx: usize,
) -> bool {
    if entries.len() <= 1 || moving_norms.is_empty() {
        return false;
    }
    let clamped_target = target_idx.min(entries.len() - 1);
    let moving_count = entries
        .iter()
        .filter(|e| moving_norms.contains(&e.norm_target))
        .count();
    if moving_count == 0 || moving_count == entries.len() {
        return false;
    }

    let old_norms: Vec<String> = entries.iter().map(|e| e.norm_target.clone()).collect();
    let target_is_moving = moving_norms.contains(&old_norms[clamped_target]);
    let first_moving_old = old_norms
        .iter()
        .position(|n| moving_norms.contains(n))
        .unwrap_or(0);

    let mut moved: Vec<BoxEntry> = Vec::with_capacity(moving_count);
    let mut rest: Vec<BoxEntry> = Vec::with_capacity(entries.len() - moving_count);
    let mut unselected_before_or_at_target = 0usize;

    for (i, e) in entries.drain(..).enumerate() {
        if moving_norms.contains(&e.norm_target) {
            moved.push(e);
        } else {
            if i < clamped_target || (i == clamped_target && !target_is_moving) {
                unselected_before_or_at_target += 1;
            }
            rest.push(e);
        }
    }

    let insert_pos = if target_is_moving || clamped_target > first_moving_old {
        unselected_before_or_at_target
    } else {
        unselected_before_or_at_target.saturating_sub(1)
    }
    .min(rest.len());

    let mut out = Vec::with_capacity(rest.len() + moved.len());
    out.extend_from_slice(&rest[..insert_pos]);
    out.extend(moved);
    out.extend_from_slice(&rest[insert_pos..]);
    let changed = out
        .iter()
        .zip(old_norms.iter())
        .any(|(a, b)| a.norm_target != *b);
    *entries = out;
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BoxAccent;

    fn mk_entry(
        name: &str,
        target: &str,
        is_dir: bool,
        mtime: u128,
        ctime: u128,
        size: u64,
    ) -> BoxEntry {
        let ext_lower = if is_dir {
            String::new()
        } else {
            Path::new(target)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase()
        };
        BoxEntry {
            name: name.to_string(),
            target: target.to_string(),
            norm_target: normalize_path(target),
            is_dir,
            type_label: file_type_label(target, is_dir),
            ext_lower,
            file_size: size,
            modified_ns: mtime,
            created_ns: ctime,
        }
    }

    fn mk_cfg(
        mode: BoxMode,
        sort_by: SortBy,
        asc: bool,
        folders_first: bool,
        manual_order: Vec<&str>,
    ) -> DesktopBoxConfig {
        DesktopBoxConfig {
            id: "test".to_string(),
            title: "test".to_string(),
            mode,
            view_mode: ViewMode::Grid,
            accent: BoxAccent::Blue,
            folder_path: None,
            extra_items: Vec::new(),
            items: Vec::new(),
            x: 0,
            y: 0,
            width: 300,
            height: 200,
            collapsed: false,
            icon_size: 36.0,
            opacity: 40,
            sort_by,
            sort_ascending: asc,
            folders_first,
            manual_order: manual_order.into_iter().map(normalize_path).collect(),
            show_type_badge: false,
            show_item_count: false,
            show_extensions: false,
            show_dot_files: false,
        }
    }

    #[test]
    fn sort_by_name_uses_natural_order_with_dirs_first() {
        let mut entries = vec![
            mk_entry("doc10", r"C:\d\doc10.txt", false, 10, 10, 100),
            mk_entry("doc2", r"C:\d\doc2.txt", false, 20, 20, 200),
            mk_entry("FolderB", r"C:\d\FolderB", true, 5, 5, 0),
            mk_entry("FolderA", r"C:\d\FolderA", true, 15, 15, 0),
        ];
        let cfg = mk_cfg(BoxMode::Folder, SortBy::Name, true, true, vec![]);
        sort_box_entries(&mut entries, &cfg);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["FolderA", "FolderB", "doc2", "doc10"]);

        let cfg_desc = mk_cfg(BoxMode::Folder, SortBy::Name, false, true, vec![]);
        sort_box_entries(&mut entries, &cfg_desc);
        let names_desc: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_desc, vec!["FolderB", "FolderA", "doc10", "doc2"]);
    }

    #[test]
    fn sort_by_modified_and_created_time_newest_first() {
        let mut entries = vec![
            mk_entry("old", r"C:\d\old.txt", false, 100, 500, 10),
            mk_entry("new_mod", r"C:\d\new.txt", false, 900, 200, 10),
            mk_entry("mid_dir", r"C:\d\mid", true, 400, 800, 0),
        ];
        let cfg_mod = mk_cfg(BoxMode::DesktopGroup, SortBy::ModifiedTime, false, false, vec![]);
        sort_box_entries(&mut entries, &cfg_mod);
        let names_mod: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_mod, vec!["new_mod", "mid_dir", "old"]);

        let cfg_cre = mk_cfg(BoxMode::DesktopGroup, SortBy::CreatedTime, false, false, vec![]);
        sort_box_entries(&mut entries, &cfg_cre);
        let names_cre: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_cre, vec!["mid_dir", "old", "new_mod"]);
    }

    #[test]
    fn sort_by_file_type_and_size_honor_folders_first() {
        let mut entries = vec![
            mk_entry("notes", r"C:\d\notes.txt", false, 1, 1, 50),
            mk_entry("report", r"C:\d\report.pdf", false, 1, 1, 5000),
            mk_entry("alpha", r"C:\d\alpha.docx", false, 1, 1, 800),
            mk_entry("Sub", r"C:\d\Sub", true, 1, 1, 0),
        ];

        let cfg_type = mk_cfg(BoxMode::Folder, SortBy::FileType, true, true, vec![]);
        sort_box_entries(&mut entries, &cfg_type);
        let names_type: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_type, vec!["Sub", "alpha", "report", "notes"]);

        let cfg_size = mk_cfg(BoxMode::Folder, SortBy::FileSize, false, true, vec![]);
        sort_box_entries(&mut entries, &cfg_size);
        let names_size: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_size, vec!["Sub", "report", "alpha", "notes"]);

        let cfg_size_mixed = mk_cfg(BoxMode::Folder, SortBy::FileSize, true, false, vec![]);
        sort_box_entries(&mut entries, &cfg_size_mixed);
        let names_mixed: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_mixed, vec!["Sub", "notes", "alpha", "report"]);
    }

    #[test]
    fn sort_manual_respects_saved_order_and_appends_new_files() {
        let mut entries = vec![
            mk_entry("a", r"C:\d\a.txt", false, 1, 1, 1),
            mk_entry("b", r"C:\d\b.txt", false, 2, 2, 1),
            mk_entry("c", r"C:\d\c.txt", false, 3, 3, 1),
            mk_entry("new_item", r"C:\d\new.txt", false, 4, 4, 1),
        ];
        let cfg = mk_cfg(
            BoxMode::DesktopInbox,
            SortBy::Manual,
            true,
            true,
            vec![r"C:\d\c.txt", r"C:\d\a.txt", r"C:\d\b.txt"],
        );
        sort_box_entries(&mut entries, &cfg);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["c", "a", "b", "new_item"]);
    }

    #[test]
    fn grid_drop_insert_slot_handles_rows_and_left_right_halves() {
        let rects = vec![
            D2D_RECT_F { left: 10.0, top: 40.0, right: 90.0, bottom: 120.0 },
            D2D_RECT_F { left: 94.0, top: 40.0, right: 174.0, bottom: 120.0 },
            D2D_RECT_F { left: 178.0, top: 40.0, right: 258.0, bottom: 120.0 },
            D2D_RECT_F { left: 10.0, top: 126.0, right: 90.0, bottom: 206.0 },
            D2D_RECT_F { left: 94.0, top: 126.0, right: 174.0, bottom: 206.0 },
        ];

        assert_eq!(
            compute_drop_insert_slot_from_rects(&[], 50.0, 60.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 0,
                anchor_idx: None,
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 25.0, 80.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 0,
                anchor_idx: Some(0),
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 75.0, 80.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 1,
                anchor_idx: Some(1),
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 240.0, 80.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 3,
                anchor_idx: Some(2),
                after_anchor: true
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 25.0, 160.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 3,
                anchor_idx: Some(3),
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 230.0, 160.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 5,
                anchor_idx: Some(4),
                after_anchor: true
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 40.0, 260.0, ViewMode::Grid),
            DropInsertSlot {
                insert_idx: 5,
                anchor_idx: Some(4),
                after_anchor: true
            }
        );
    }

    #[test]
    fn list_drop_insert_slot_handles_top_middle_and_bottom() {
        let rects = vec![
            D2D_RECT_F { left: 10.0, top: 40.0, right: 240.0, bottom: 70.0 },
            D2D_RECT_F { left: 10.0, top: 73.0, right: 240.0, bottom: 103.0 },
            D2D_RECT_F { left: 10.0, top: 106.0, right: 240.0, bottom: 136.0 },
        ];

        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 100.0, 48.0, ViewMode::List),
            DropInsertSlot {
                insert_idx: 0,
                anchor_idx: Some(0),
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 100.0, 80.0, ViewMode::List),
            DropInsertSlot {
                insert_idx: 1,
                anchor_idx: Some(1),
                after_anchor: false
            }
        );
        assert_eq!(
            compute_drop_insert_slot_from_rects(&rects, 100.0, 128.0, ViewMode::List),
            DropInsertSlot {
                insert_idx: 3,
                anchor_idx: Some(2),
                after_anchor: true
            }
        );
    }

    #[test]
    fn insert_shortcut_entries_and_manual_order_preserve_exact_drop_position() {
        let mut items = vec![
            ShortcutEntry {
                name: "A".to_string(),
                target: r"C:\d\a.lnk".to_string(),
            },
            ShortcutEntry {
                name: "B".to_string(),
                target: r"C:\d\b.lnk".to_string(),
            },
            ShortcutEntry {
                name: "C".to_string(),
                target: r"C:\d\c.lnk".to_string(),
            },
        ];

        insert_shortcut_entries_at(
            &mut items,
            vec![ShortcutEntry {
                name: "X".to_string(),
                target: r"C:\d\x.lnk".to_string(),
            }],
            1,
        );
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["A", "X", "B", "C"]);

        insert_shortcut_entries_at(
            &mut items,
            vec![ShortcutEntry {
                name: "A".to_string(),
                target: r"C:\D\A.LNK".to_string(),
            }],
            3,
        );
        let names2: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names2, vec!["X", "B", "A", "C"]);

        let mut manual: Vec<String> = vec![r"C:\d\1.txt", r"C:\d\2.txt", r"C:\d\3.txt"]
            .into_iter()
            .map(normalize_path)
            .collect();
        insert_manual_order_at(
            &mut manual,
            vec![normalize_path(r"C:\d\n1.txt"), normalize_path(r"C:\d\n2.txt")],
            1,
        );
        assert_eq!(
            manual,
            vec![
                normalize_path(r"C:\d\1.txt"),
                normalize_path(r"C:\d\n1.txt"),
                normalize_path(r"C:\d\n2.txt"),
                normalize_path(r"C:\d\2.txt"),
                normalize_path(r"C:\d\3.txt"),
            ]
        );
    }

    #[test]
    fn selected_target_tracks_item_across_insert_remove_reorder_and_delete() {
        let entries_initial = vec![
            mk_entry("B", r"C:\d\B.txt", false, 10, 10, 1),
            mk_entry("C", r"C:\d\C.txt", false, 20, 20, 1),
        ];
        let sel = Some(normalize_path(r"C:\d\C.txt"));
        assert_eq!(resolve_selected_index(&entries_initial, &sel), Some(1));

        let entries_after_insert = vec![
            mk_entry("A", r"C:\d\A.txt", false, 30, 30, 1),
            mk_entry("B", r"C:\d\B.txt", false, 10, 10, 1),
            mk_entry("C", r"C:\d\C.txt", false, 20, 20, 1),
        ];
        assert_eq!(resolve_selected_index(&entries_after_insert, &sel), Some(2));

        let entries_reordered = vec![
            mk_entry("C", r"C:\d\C.txt", false, 20, 20, 1),
            mk_entry("B", r"C:\d\B.txt", false, 10, 10, 1),
        ];
        assert_eq!(resolve_selected_index(&entries_reordered, &sel), Some(0));

        let entries_deleted = vec![mk_entry("B", r"C:\d\B.txt", false, 10, 10, 1)];
        assert_eq!(resolve_selected_index(&entries_deleted, &sel), None);
    }

    #[test]
    fn desktop_group_cut_paste_uses_virtual_move_without_renaming() {
        let desktops = vec![
            PathBuf::from(r"C:\Users\demo\Desktop"),
            PathBuf::from(r"C:\Users\Public\Desktop"),
        ];
        let sources = vec![
            r"C:\Users\demo\Desktop\example.txt".to_string(),
            r"C:\Users\Public\Desktop\tool.lnk".to_string(),
            r"D:\Work\outside_tracked.pdf".to_string(),
            r"D:\Work\outside_untracked.pdf".to_string(),
        ];

        let mut tracked_virtual = HashSet::new();
        tracked_virtual.insert(normalize_path(r"D:\Work\outside_tracked.pdf"));

        let plan_cut = plan_box_paste(
            BoxMode::DesktopGroup,
            &sources,
            true,
            &desktops,
            &tracked_virtual,
        );
        assert_eq!(
            plan_cut,
            PastePlan::VirtualDesktopMove {
                virtual_desktop_sources: vec![
                    r"C:\Users\demo\Desktop\example.txt".to_string(),
                    r"C:\Users\Public\Desktop\tool.lnk".to_string(),
                    r"D:\Work\outside_tracked.pdf".to_string(),
                ],
                external_sources: vec![r"D:\Work\outside_untracked.pdf".to_string()],
            }
        );

        let plan_inbox = plan_box_paste(
            BoxMode::DesktopInbox,
            &[r"D:\Work\outside_tracked.pdf".to_string()],
            true,
            &desktops,
            &tracked_virtual,
        );
        assert_eq!(
            plan_inbox,
            PastePlan::VirtualDesktopMove {
                virtual_desktop_sources: Vec::new(),
                external_sources: Vec::new(),
            }
        );

        let plan_copy = plan_box_paste(
            BoxMode::DesktopGroup,
            &sources,
            false,
            &desktops,
            &tracked_virtual,
        );
        assert_eq!(
            plan_copy,
            PastePlan::DiskCopyOrMove {
                sources: sources.clone(),
                is_cut: false,
            }
        );

        let plan_folder =
            plan_box_paste(BoxMode::Folder, &sources, true, &desktops, &tracked_virtual);
        assert_eq!(
            plan_folder,
            PastePlan::DiskCopyOrMove {
                sources,
                is_cut: true,
            }
        );
    }

    #[test]
    fn folder_rename_updates_mapped_folder_path_and_nested_entries() {
        let mut cfg = AppConfig {
            boxes: vec![
                DesktopBoxConfig {
                    id: "folder-direct".to_string(),
                    title: "旧项目".to_string(),
                    folder_path: Some(r"D:\Work\ProjectA".to_string()),
                    ..mk_cfg(
                        BoxMode::Folder,
                        SortBy::Manual,
                        true,
                        true,
                        vec![r"D:\Work\ProjectA\spec.pdf"],
                    )
                },
                DesktopBoxConfig {
                    id: "folder-nested".to_string(),
                    title: "子目录".to_string(),
                    folder_path: Some(r"D:\Work\ProjectA\Sub\Docs".to_string()),
                    ..mk_cfg(BoxMode::Folder, SortBy::Name, true, true, vec![])
                },
                DesktopBoxConfig {
                    id: "folder-sibling".to_string(),
                    title: "同名不同目录".to_string(),
                    folder_path: Some(r"D:\Work\ProjectA_Backup".to_string()),
                    ..mk_cfg(BoxMode::Folder, SortBy::Name, true, true, vec![])
                },
                DesktopBoxConfig {
                    id: "group-1".to_string(),
                    title: "分组".to_string(),
                    items: vec![
                        ShortcutEntry {
                            name: "ProjectA".to_string(),
                            target: r"D:\Work\ProjectA".to_string(),
                        },
                        ShortcutEntry {
                            name: "spec".to_string(),
                            target: r"D:\Work\ProjectA\Sub\spec.pdf".to_string(),
                        },
                    ],
                    ..mk_cfg(
                        BoxMode::DesktopGroup,
                        SortBy::Manual,
                        true,
                        true,
                        vec![r"D:\Work\ProjectA", r"D:\Work\ProjectA\Sub\spec.pdf"],
                    )
                },
            ],
            free_icons: vec![crate::config::FreeIconConfig {
                id: "free-1".to_string(),
                target: r"D:\Work\ProjectA\note.txt".to_string(),
                x: 80,
                y: 100,
            }],
            ..AppConfig::default()
        };
        cfg.dock.pinned = vec![crate::config::DockPin {
            name: "ProjectA".to_string(),
            target: r"D:\Work\ProjectA\bin\app.exe".to_string(),
            args: String::new(),
            resolved_exe: Some(r"D:\Work\ProjectA\bin\app.exe".to_string()),
        }];

        rewrite_config_paths_after_rename(
            &mut cfg,
            Path::new(r"D:\Work\ProjectA"),
            Path::new(r"D:\Work\ProjectRenamed"),
            true,
        );

        assert_eq!(
            cfg.boxes[0].folder_path.as_deref(),
            Some(r"D:\Work\ProjectRenamed")
        );
        assert_eq!(
            cfg.boxes[0].manual_order,
            vec![normalize_path(r"D:\Work\ProjectRenamed\spec.pdf")]
        );
        assert_eq!(
            cfg.boxes[1].folder_path.as_deref(),
            Some(r"D:\Work\ProjectRenamed\Sub\Docs")
        );
        assert_eq!(
            cfg.boxes[2].folder_path.as_deref(),
            Some(r"D:\Work\ProjectA_Backup")
        );
        assert_eq!(cfg.boxes[3].items[0].target, r"D:\Work\ProjectRenamed");
        assert_eq!(cfg.boxes[3].items[0].name, "ProjectRenamed");
        assert_eq!(
            cfg.boxes[3].items[1].target,
            r"D:\Work\ProjectRenamed\Sub\spec.pdf"
        );
        assert_eq!(cfg.boxes[3].items[1].name, "spec");
        assert_eq!(
            cfg.free_icons[0].target,
            r"D:\Work\ProjectRenamed\note.txt"
        );
        assert_eq!(
            cfg.dock.pinned[0].target,
            r"D:\Work\ProjectRenamed\bin\app.exe"
        );
        assert_eq!(
            cfg.dock.pinned[0].resolved_exe.as_deref(),
            Some(r"D:\Work\ProjectRenamed\bin\app.exe")
        );
    }

    #[test]
    fn shift_range_selection_handles_forward_reverse_and_stale_anchor() {
        let entries = vec![
            mk_entry("a", r"C:\d\a.txt", false, 0, 0, 1),
            mk_entry("b", r"C:\d\b.txt", false, 0, 0, 1),
            mk_entry("c", r"C:\d\c.txt", false, 0, 0, 1),
            mk_entry("d", r"C:\d\d.txt", false, 0, 0, 1),
        ];

        let fwd = compute_shift_range_selection(&entries, Some(&entries[1].norm_target), 3);
        assert_eq!(resolve_selected_indices(&entries, &fwd), vec![1, 2, 3]);

        let rev = compute_shift_range_selection(&entries, Some(&entries[3].norm_target), 1);
        assert_eq!(resolve_selected_indices(&entries, &rev), vec![1, 2, 3]);

        let stale = compute_shift_range_selection(&entries, Some(r"c:\d\missing.txt"), 2);
        assert_eq!(resolve_selected_indices(&entries, &stale), vec![2]);
    }

    #[test]
    fn marquee_hit_test_normalizes_direction_and_clips_to_viewport() {
        let rects = vec![
            D2D_RECT_F {
                left: 10.0,
                top: 20.0,
                right: 70.0,
                bottom: 80.0,
            },
            D2D_RECT_F {
                left: 90.0,
                top: 20.0,
                right: 150.0,
                bottom: 80.0,
            },
            D2D_RECT_F {
                left: 10.0,
                top: 120.0,
                right: 70.0,
                bottom: 180.0,
            },
        ];
        // 从右下向左上反拉
        let sel = compute_marquee_rect(120.0, 90.0, 40.0, 40.0);
        assert_eq!(hit_test_marquee_indices(&rects, sel, 36.0, 110.0), vec![0, 1]);

        // 视口外的项即便数学矩形覆盖也不应命中
        let sel_clipped = compute_marquee_rect(0.0, 115.0, 80.0, 160.0);
        assert!(hit_test_marquee_indices(&rects, sel_clipped, 36.0, 110.0).is_empty());

        // 内容坐标系跨视口框选：向下滚动 100px 后，已滚出顶部的条目 0（视口 top=-80..=-20，内容 top=20..=80）仍被选中
        let scrolled_rects = vec![
            D2D_RECT_F {
                left: 10.0,
                top: -80.0,
                right: 70.0,
                bottom: -20.0,
            },
            D2D_RECT_F {
                left: 10.0,
                top: 20.0,
                right: 70.0,
                bottom: 80.0,
            },
        ];
        let sel_content = compute_marquee_rect(0.0, 30.0, 80.0, 160.0);
        assert_eq!(
            hit_test_marquee_content_indices(&scrolled_rects, 100.0, sel_content),
            vec![0, 1]
        );
    }

    #[test]
    fn group_reorder_moves_selected_block_preserving_relative_order() {
        let make = || {
            vec![
                mk_entry("0", r"C:\d\0.txt", false, 0, 0, 1),
                mk_entry("1", r"C:\d\1.txt", false, 0, 0, 1),
                mk_entry("2", r"C:\d\2.txt", false, 0, 0, 1),
                mk_entry("3", r"C:\d\3.txt", false, 0, 0, 1),
                mk_entry("4", r"C:\d\4.txt", false, 0, 0, 1),
            ]
        };

        // 选中 {1, 3} 拖到末尾索引 4 -> 0, 2, 4, 1, 3
        let mut entries = make();
        let moving: HashSet<String> = [entries[1].norm_target.clone(), entries[3].norm_target.clone()]
            .into_iter()
            .collect();
        assert!(reorder_group_preserving_relative_order(&mut entries, &moving, 4));
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["0", "2", "4", "1", "3"]);

        // 选中 {2, 4} 拖到开头索引 0 -> 2, 4, 0, 1, 3
        let mut entries2 = make();
        let moving2: HashSet<String> = [entries2[2].norm_target.clone(), entries2[4].norm_target.clone()]
            .into_iter()
            .collect();
        assert!(reorder_group_preserving_relative_order(&mut entries2, &moving2, 0));
        let names2: Vec<&str> = entries2.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names2, vec!["2", "4", "0", "1", "3"]);
    }
}
