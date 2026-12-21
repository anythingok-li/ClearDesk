use windows::core::PCWSTR;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowRect, SetWindowPos, HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER,
};

use crate::config::{DesktopBoxConfig, ViewMode, MIN_BOX_WIDTH_DIP};
use crate::d2d::GpuContext;
use crate::guide::snap_box_and_guides;
use crate::icon::IconPool;
use crate::ui::window_drag::{compute_proposed_resize_rect, hit_resize_edge, ResizeEdge};
use crate::util::reorder_vec_item;
use crate::win32::{primary_monitor_and_dock_bottom, scale_f32, scale_i32, unscale_i32};
use crate::win32_raii::track_mouse_leave;

use super::model::{
    compute_drop_insert_slot_from_rects, compute_marquee_rect, compute_shift_range_selection,
    hit_test_marquee_content_indices, reorder_group_preserving_relative_order,
    resolve_selected_index, DropInsertSlot,
};
use super::{
    BoxDblClickAction, BoxLeftDownAction, BoxMouseMoveOutcome, DesktopBoxWindow, DragAction,
    HeaderBtn, ReorderBackup, HEADER_HEIGHT_DIP, RESIZE_CORNER_DIP, RESIZE_EDGE_DIP,
    RESIZE_TOP_EDGE_DIP,
};

pub fn header_btn_tooltip_text(btn: HeaderBtn, view_mode: ViewMode, collapsed: bool) -> Option<&'static str> {
    match btn {
        HeaderBtn::NewItem => Some("新建文件夹或文档"),
        HeaderBtn::ToggleView => Some(match view_mode {
            ViewMode::Grid => "切换为紧凑列表视图",
            ViewMode::List => "切换为图标网格视图",
        }),
        HeaderBtn::Collapse => Some(if collapsed {
            "展开此格子"
        } else {
            "折叠此格子"
        }),
        HeaderBtn::Menu => Some("格子设置与更多操作"),
        HeaderBtn::None => None,
    }
}

impl DesktopBoxWindow {
    pub(super) fn header_btn_rect(&self, win_w: f32, slot_from_right: usize) -> D2D_RECT_F {
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let btn = scale_f32(24.0, self.dpi);
        let gap = scale_f32(3.0, self.dpi);
        let right_margin = scale_f32(8.0, self.dpi);
        let top = (hh - btn) * 0.5;
        let right = win_w - right_margin - (slot_from_right as f32) * (btn + gap);
        D2D_RECT_F {
            left: right - btn,
            top,
            right,
            bottom: top + btn,
        }
    }

    pub(super) fn menu_btn_rect(&self, win_w: f32) -> D2D_RECT_F {
        self.header_btn_rect(win_w, 0)
    }

    pub(super) fn collapse_btn_rect(&self, win_w: f32) -> D2D_RECT_F {
        self.header_btn_rect(win_w, 1)
    }

    pub(super) fn view_btn_rect(&self, win_w: f32) -> D2D_RECT_F {
        self.header_btn_rect(win_w, 2)
    }

    pub(super) fn new_item_btn_rect(&self, win_w: f32) -> D2D_RECT_F {
        self.header_btn_rect(win_w, 3)
    }

    pub fn header_btn_screen_rect(&self, btn: HeaderBtn) -> Option<RECT> {
        let mut wr = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut wr).ok()?;
        }
        let w = self.win_w as f32;
        let r = match btn {
            HeaderBtn::NewItem => self.new_item_btn_rect(w),
            HeaderBtn::ToggleView => self.view_btn_rect(w),
            HeaderBtn::Collapse => self.collapse_btn_rect(w),
            HeaderBtn::Menu => self.menu_btn_rect(w),
            HeaderBtn::None => return None,
        };
        Some(RECT {
            left: wr.left + r.left.round() as i32,
            top: wr.top + r.top.round() as i32,
            right: wr.left + r.right.round() as i32,
            bottom: wr.top + r.bottom.round() as i32,
        })
    }

    pub(super) fn scrollbar_thumb_rect(&self, win_w: f32, win_h: f32) -> D2D_RECT_F {
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let content_top = hh + scale_f32(2.0, self.dpi);
        let content_bottom = win_h - scale_f32(6.0, self.dpi);
        let content_h = (content_bottom - content_top).max(1.0);
        let ratio = content_h / (content_h + self.max_scroll.max(0.0));
        let thumb_h = (content_h * ratio).max(scale_f32(24.0, self.dpi));
        let track_h = (content_h - thumb_h).max(1.0);
        let thumb_y = if self.max_scroll > 0.0 {
            content_top + (self.scroll_y / self.max_scroll).clamp(0.0, 1.0) * track_h
        } else {
            content_top
        };
        let active =
            self.scrollbar_hovered || matches!(self.drag, DragAction::ScrollbarDrag { .. });
        let sb_w = scale_f32(if active { 6.0 } else { 3.5 }, self.dpi);
        let right = win_w - scale_f32(2.5, self.dpi);
        D2D_RECT_F {
            left: right - sb_w,
            top: thumb_y,
            right,
            bottom: thumb_y + thumb_h,
        }
    }

    fn hit_scrollbar_track(&self, x: f32, y: f32, collapsed: bool) -> bool {
        if collapsed || self.max_scroll <= 1.0 {
            return false;
        }
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let hit_w = scale_f32(12.0, self.dpi);
        x >= self.win_w as f32 - hit_w && x <= self.win_w as f32 && y >= hh && y <= self.win_h as f32
    }

    pub(super) fn point_in_rect(x: f32, y: f32, r: D2D_RECT_F) -> bool {
        x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
    }

    /// 宽度 < 215 DIP 时始终保持紧凑 2 按钮（折叠 + 菜单），即使悬停也不挤占窄格子标题栏空间
    pub(super) fn show_secondary_header_btns(&self, win_w: f32, cfg: &DesktopBoxConfig) -> bool {
        if cfg.collapsed {
            return false;
        }
        win_w >= scale_f32(215.0, self.dpi)
    }

    pub fn is_window_move_or_resize(&self) -> bool {
        matches!(
            self.drag,
            DragAction::MoveWindow { .. } | DragAction::ResizeWindow { .. }
        )
    }

    pub(super) fn hit_header_btn(&self, x: f32, y: f32, cfg: &DesktopBoxConfig) -> HeaderBtn {
        let win_w = self.win_w as f32;
        if Self::point_in_rect(x, y, self.menu_btn_rect(win_w)) {
            return HeaderBtn::Menu;
        }
        if Self::point_in_rect(x, y, self.collapse_btn_rect(win_w)) {
            return HeaderBtn::Collapse;
        }
        if self.show_secondary_header_btns(win_w, cfg) {
            if Self::point_in_rect(x, y, self.view_btn_rect(win_w)) {
                return HeaderBtn::ToggleView;
            }
            if Self::target_dir_for_ops(cfg).is_some()
                && Self::point_in_rect(x, y, self.new_item_btn_rect(win_w))
            {
                return HeaderBtn::NewItem;
            }
        }
        HeaderBtn::None
    }

    pub(super) fn hit_edge(&self, x: f32, y: f32, cfg: &DesktopBoxConfig) -> ResizeEdge {
        if self.hit_header_btn(x, y, cfg) != HeaderBtn::None {
            return ResizeEdge::NONE;
        }
        hit_resize_edge(
            x,
            y,
            self.win_w as f32,
            self.win_h as f32,
            scale_f32(RESIZE_EDGE_DIP, self.dpi),
            scale_f32(RESIZE_TOP_EDGE_DIP, self.dpi),
            scale_f32(RESIZE_EDGE_DIP, self.dpi),
            scale_f32(RESIZE_CORNER_DIP, self.dpi),
            cfg.collapsed,
            true,
        )
    }

    pub fn active_resize_cursor(&self, x: f32, y: f32, cfg: &DesktopBoxConfig) -> Option<PCWSTR> {
        if let DragAction::ResizeWindow { edge, .. } = self.drag {
            if !edge.is_none() {
                return Some(edge.cursor_id());
            }
        }
        if self.drag == DragAction::None && !self.hit_scrollbar_track(x, y, cfg.collapsed) {
            let edge = self.hit_edge(x, y, cfg);
            if !edge.is_none() {
                return Some(edge.cursor_id());
            }
        }
        None
    }

    fn find_reorder_target(&self, x: f32, y: f32, view_mode: ViewMode) -> Option<usize> {
        if self.item_rects.is_empty() {
            return None;
        }
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        if y < hh {
            return None;
        }
        for (i, r) in self.item_rects.iter().enumerate() {
            if Self::point_in_rect(x, y, *r) {
                return Some(i);
            }
        }
        let mut best: Option<(usize, f32)> = None;
        let win_h = self.win_h as f32;
        for (i, r) in self.item_rects.iter().enumerate() {
            if r.bottom < hh || r.top > win_h {
                continue;
            }
            let dist = match view_mode {
                ViewMode::List => ((r.top + r.bottom) * 0.5 - y).abs(),
                ViewMode::Grid => {
                    let cx = (r.left + r.right) * 0.5;
                    let cy = (r.top + r.bottom) * 0.5;
                    (cx - x).hypot(cy - y)
                }
            };
            if best.map(|b| dist < b.1).unwrap_or(true) {
                best = Some((i, dist));
            }
        }
        best.map(|b| b.0)
    }

    pub fn hit_item(&self, x: f32, y: f32, collapsed: bool) -> Option<usize> {
        if collapsed {
            return None;
        }
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        if y < hh || self.hit_scrollbar_track(x, y, collapsed) {
            return None;
        }
        for (i, r) in self.item_rects.iter().enumerate() {
            if Self::point_in_rect(x, y, *r) {
                return Some(i);
            }
        }
        None
    }

    pub fn compute_drop_insert_slot(
        &self,
        screen_pt: POINT,
        cfg: &DesktopBoxConfig,
    ) -> DropInsertSlot {
        if cfg.collapsed || self.item_rects.is_empty() {
            return DropInsertSlot {
                insert_idx: self.entries.len(),
                anchor_idx: None,
                after_anchor: false,
            };
        }
        let mut pt = screen_pt;
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let content_top = scale_f32(HEADER_HEIGHT_DIP + 2.0, self.dpi);
        compute_drop_insert_slot_from_rects(
            &self.item_rects,
            pt.x as f32,
            (pt.y as f32).max(content_top),
            cfg.view_mode,
        )
    }

    pub fn auto_scroll_for_screen_pt(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
        screen_pt: POINT,
    ) {
        if cfg.collapsed || self.max_scroll <= 1.0 {
            return;
        }
        let mut pt = screen_pt;
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let y = pt.y as f32;
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let win_h = self.win_h as f32;
        let edge_zone = scale_f32(22.0, self.dpi);
        let prev = self.scroll_y;
        if y >= hh && y < hh + edge_zone && self.scroll_y > 0.0 {
            self.scroll_y = (self.scroll_y - scale_f32(10.0, self.dpi)).max(0.0);
        } else if y > win_h - edge_zone && y <= win_h && self.scroll_y < self.max_scroll {
            self.scroll_y = (self.scroll_y + scale_f32(10.0, self.dpi)).min(self.max_scroll);
        }
        if (self.scroll_y - prev).abs() > 0.01 {
            self.render(gpu, icons, cfg);
        }
    }

    /// 拖拽框选 / 格内排序停靠在上下滚动边缘区时，由 35ms 定时器驱动持续平滑滚屏
    pub fn on_auto_scroll_tick(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) {
        if cfg.collapsed || self.max_scroll <= 1.0 {
            self.stop_auto_scroll_timer();
            return;
        }
        let mut cur = POINT::default();
        unsafe {
            if GetCursorPos(&mut cur).is_err() {
                self.stop_auto_scroll_timer();
                return;
            }
            let _ = ScreenToClient(self.hwnd, &mut cur);
        }
        let x = cur.x as f32;
        let y = cur.y as f32;
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let content_bottom = self.win_h as f32 - scale_f32(6.0, self.dpi);
        let edge_zone = scale_f32(22.0, self.dpi);
        let step = scale_f32(10.0, self.dpi);
        let prev = self.scroll_y;

        match self.drag {
            DragAction::MarqueeSelect {
                start_x,
                start_content_y,
                ..
            } => {
                if y < hh + edge_zone && self.scroll_y > 0.0 {
                    self.scroll_y = (self.scroll_y - step).max(0.0);
                } else if y > content_bottom - edge_zone && self.scroll_y < self.max_scroll {
                    self.scroll_y = (self.scroll_y + step).min(self.max_scroll);
                } else {
                    self.stop_auto_scroll_timer();
                    return;
                }
                if (self.scroll_y - prev).abs() <= 0.01 {
                    self.stop_auto_scroll_timer();
                    return;
                }
                let sel_content_rect =
                    compute_marquee_rect(start_x, start_content_y, x, y + self.scroll_y);
                let hits = hit_test_marquee_content_indices(
                    &self.item_rects,
                    prev,
                    sel_content_rect,
                );
                let mut next = self.marquee_base.clone();
                let mut last_hit = None;
                for idx in hits {
                    if let Some(e) = self.entries.get(idx) {
                        next.insert(e.norm_target.clone());
                        last_hit = Some(e.norm_target.clone());
                    }
                }
                self.selected_targets = next;
                if let Some(lh) = last_hit {
                    self.primary_selected = Some(lh.clone());
                    if self.selection_anchor.is_none() {
                        self.selection_anchor = Some(lh);
                    }
                } else if self.selected_targets.is_empty() {
                    self.primary_selected = None;
                }
                self.drag = DragAction::MarqueeSelect {
                    start_x,
                    start_content_y,
                    cur_x: x,
                    cur_y: y,
                };
                self.render(gpu, icons, cfg);
            }
            DragAction::ReorderItem {
                mut entry_idx,
                mut moved,
                ..
            } => {
                if y >= hh && y < hh + edge_zone && self.scroll_y > 0.0 {
                    self.scroll_y = (self.scroll_y - step).max(0.0);
                } else if y > content_bottom - edge_zone
                    && y <= self.win_h as f32
                    && self.scroll_y < self.max_scroll
                {
                    self.scroll_y = (self.scroll_y + step).min(self.max_scroll);
                } else {
                    self.stop_auto_scroll_timer();
                    return;
                }
                if (self.scroll_y - prev).abs() <= 0.01 {
                    self.stop_auto_scroll_timer();
                    return;
                }
                self.render(gpu, icons, cfg);
                if self.entries.len() > 1 {
                    if let Some(target_idx) = self.find_reorder_target(x, y, cfg.view_mode) {
                        let is_multi = self
                            .reorder_backup
                            .as_ref()
                            .is_some_and(|b| b.moving_norms.len() > 1);
                        if is_multi {
                            if let Some(bak) = self.reorder_backup.as_ref() {
                                if reorder_group_preserving_relative_order(
                                    &mut self.entries,
                                    &bak.moving_norms,
                                    target_idx,
                                ) {
                                    moved = true;
                                    let anchor_norm =
                                        crate::util::normalize_path(&bak.anchor_target);
                                    if let Some(pos) = self
                                        .entries
                                        .iter()
                                        .position(|e| e.norm_target == anchor_norm)
                                    {
                                        entry_idx = pos;
                                    }
                                }
                            }
                        } else if target_idx != entry_idx
                            && target_idx < self.entries.len()
                            && reorder_vec_item(&mut self.entries, entry_idx, target_idx)
                        {
                            entry_idx = target_idx;
                            moved = true;
                            if let Some(ent) = self.entries.get(entry_idx) {
                                self.primary_selected = Some(ent.norm_target.clone());
                            }
                        }
                    }
                }
                self.drag = DragAction::ReorderItem {
                    entry_idx,
                    cur_x: x,
                    cur_y: y,
                    moved,
                };
                self.render(gpu, icons, cfg);
            }
            _ => {
                self.stop_auto_scroll_timer();
            }
        }
    }

    pub(super) fn on_mouse_move(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        x: f32,
        y: f32,
        cfg: &mut DesktopBoxConfig,
        other_box_rects: &[RECT],
    ) -> BoxMouseMoveOutcome {
        let entered = !self.mouse_in;
        if entered {
            self.mouse_in = true;
            track_mouse_leave(self.hwnd);
        }

        match self.drag {
            DragAction::ScrollbarDrag {
                start_y,
                start_scroll,
            } => {
                let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
                let content_top = hh + scale_f32(2.0, self.dpi);
                let content_bottom = self.win_h as f32 - scale_f32(6.0, self.dpi);
                let content_h = (content_bottom - content_top).max(1.0);
                let thumb = self.scrollbar_thumb_rect(self.win_w as f32, self.win_h as f32);
                let thumb_h = (thumb.bottom - thumb.top).max(scale_f32(24.0, self.dpi));
                let track_h = (content_h - thumb_h).max(1.0);
                let next = (start_scroll + (y - start_y) * (self.max_scroll / track_h))
                    .clamp(0.0, self.max_scroll);
                if (next - self.scroll_y).abs() > 0.5 {
                    self.scroll_y = next;
                    self.render(gpu, icons, cfg);
                }
                return BoxMouseMoveOutcome::None;
            }
            DragAction::MoveWindow {
                start_cursor_x,
                start_cursor_y,
                start_win_x,
                start_win_y,
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let w = wr.right - wr.left;
                let h = wr.bottom - wr.top;
                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let bounds = RECT {
                    left: rc_mon.left,
                    top: rc_mon.top,
                    right: rc_mon.right,
                    bottom: safe_bottom,
                };
                let proposed = RECT {
                    left: start_win_x + (cur.x - start_cursor_x),
                    top: start_win_y + (cur.y - start_cursor_y),
                    right: start_win_x + (cur.x - start_cursor_x) + w,
                    bottom: start_win_y + (cur.y - start_cursor_y) + h,
                };
                let threshold = scale_i32(9, self.dpi);
                let (nx, ny, lines) =
                    snap_box_and_guides(proposed, other_box_rects, bounds, threshold);
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_BOTTOM,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                return BoxMouseMoveOutcome::Guides(lines, self.dpi);
            }
            DragAction::ResizeWindow {
                edge,
                start_cursor_x,
                start_cursor_y,
                start_rect,
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let dx = cur.x - start_cursor_x;
                let dy = cur.y - start_cursor_y;
                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let bounds = RECT {
                    left: rc_mon.left,
                    top: rc_mon.top,
                    right: rc_mon.right,
                    bottom: safe_bottom,
                };
                let min_w = scale_i32(MIN_BOX_WIDTH_DIP, self.dpi);
                let min_h = if cfg.collapsed {
                    start_rect.bottom - start_rect.top
                } else {
                    scale_i32(110, self.dpi)
                };
                let eff_edge = ResizeEdge {
                    left: edge.left,
                    right: edge.right,
                    top: edge.top && !cfg.collapsed,
                    bottom: edge.bottom && !cfg.collapsed,
                };
                let proposed = compute_proposed_resize_rect(eff_edge, start_rect, dx, dy);
                let threshold = scale_i32(9, self.dpi);
                let (next_rc, lines) = crate::guide::snap_resize_and_guides(
                    proposed,
                    eff_edge.left,
                    eff_edge.right,
                    eff_edge.top,
                    eff_edge.bottom,
                    min_w,
                    min_h,
                    other_box_rects,
                    bounds,
                    threshold,
                );

                let nw = (next_rc.right - next_rc.left).max(min_w);
                let nh = if cfg.collapsed {
                    start_rect.bottom - start_rect.top
                } else {
                    (next_rc.bottom - next_rc.top).max(min_h)
                };

                if next_rc.left != wr.left
                    || next_rc.top != wr.top
                    || nw != (wr.right - wr.left)
                    || nh != (wr.bottom - wr.top)
                {
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            next_rc.left,
                            next_rc.top,
                            nw,
                            nh,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    self.win_w = nw.max(2) as u32;
                    self.win_h = nh.max(2) as u32;
                    if self.should_render_drag_frame() {
                        if let Some(s) = self.surface.as_mut() {
                            let _ = s.resize(gpu, self.win_w, self.win_h);
                        }
                        self.render(gpu, icons, cfg);
                    }
                }
                return BoxMouseMoveOutcome::Guides(lines, self.dpi);
            }
            DragAction::PendingItemDrag {
                entry_idx,
                start_x,
                start_y,
            } => {
                let threshold = scale_f32(10.0, self.dpi);
                if (x - start_x).hypot(y - start_y) >= threshold {
                    let verified_idx =
                        resolve_selected_index(&self.entries, &self.pending_drag_target)
                            .or(Some(entry_idx));
                    self.pending_drag_target = None;
                    self.pending_collapse_single = None;
                    if let Some(v_idx) = verified_idx {
                        let picked = self
                            .entries
                            .get(v_idx)
                            .map(|e| (e.norm_target.clone(), e.target.clone()));
                        if let Some((norm_target, target_path)) = picked {
                            let mut moving_norms = std::collections::HashSet::new();
                            if self.selected_targets.contains(&norm_target)
                                && self.selected_targets.len() > 1
                            {
                                moving_norms = self.selected_targets.clone();
                            } else {
                                moving_norms.insert(norm_target.clone());
                                self.set_single_selection(norm_target);
                            }
                            self.reorder_backup = Some(ReorderBackup {
                                anchor_target: target_path,
                                moving_norms,
                                prev_entries: self.entries.clone(),
                            });
                            self.drag = DragAction::ReorderItem {
                                entry_idx: v_idx,
                                cur_x: x,
                                cur_y: y,
                                moved: false,
                            };
                            self.hovered_idx = None;
                            unsafe {
                                SetCapture(self.hwnd);
                            }
                            self.render(gpu, icons, cfg);
                        } else {
                            self.drag = DragAction::None;
                        }
                    } else {
                        self.drag = DragAction::None;
                    }
                }
                return BoxMouseMoveOutcome::None;
            }
            DragAction::MarqueeSelect {
                start_x,
                start_content_y,
                ..
            } => {
                let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
                let content_bottom = self.win_h as f32 - scale_f32(6.0, self.dpi);
                let edge_zone = scale_f32(22.0, self.dpi);
                let prev_scroll = self.scroll_y;
                let mut at_scroll_edge = false;
                if self.max_scroll > 1.0 {
                    if y < hh + edge_zone && self.scroll_y > 0.0 {
                        at_scroll_edge = true;
                        self.scroll_y = (self.scroll_y - scale_f32(10.0, self.dpi)).max(0.0);
                    } else if y > content_bottom - edge_zone && self.scroll_y < self.max_scroll {
                        at_scroll_edge = true;
                        self.scroll_y =
                            (self.scroll_y + scale_f32(10.0, self.dpi)).min(self.max_scroll);
                    }
                }
                if at_scroll_edge {
                    self.start_auto_scroll_timer();
                } else {
                    self.stop_auto_scroll_timer();
                }
                // 在内容坐标系做跨视口相交检测，滚出顶部的已框选条目不会丢失
                let sel_content_rect =
                    compute_marquee_rect(start_x, start_content_y, x, y + self.scroll_y);
                let hits = hit_test_marquee_content_indices(
                    &self.item_rects,
                    prev_scroll,
                    sel_content_rect,
                );
                let mut next = self.marquee_base.clone();
                let mut last_hit = None;
                for idx in hits {
                    if let Some(e) = self.entries.get(idx) {
                        next.insert(e.norm_target.clone());
                        last_hit = Some(e.norm_target.clone());
                    }
                }
                let selection_changed = next != self.selected_targets;
                self.selected_targets = next;
                if let Some(lh) = last_hit {
                    self.primary_selected = Some(lh.clone());
                    if self.selection_anchor.is_none() {
                        self.selection_anchor = Some(lh);
                    }
                } else if self.selected_targets.is_empty() {
                    self.primary_selected = None;
                }
                self.drag = DragAction::MarqueeSelect {
                    start_x,
                    start_content_y,
                    cur_x: x,
                    cur_y: y,
                };
                if selection_changed
                    || (self.scroll_y - prev_scroll).abs() > 0.01
                    || self.should_render_drag_frame()
                {
                    self.render(gpu, icons, cfg);
                }
                return BoxMouseMoveOutcome::None;
            }
            DragAction::ReorderItem {
                mut entry_idx,
                mut moved,
                ..
            } => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let out_pad = scale_i32(6, self.dpi);
                let outside_box = cur.x < wr.left - out_pad
                    || cur.x > wr.right + out_pad
                    || cur.y < wr.top - out_pad
                    || cur.y > wr.bottom + out_pad;

                if outside_box {
                    self.stop_auto_scroll_timer();
                    self.cross_drag_ext_since = None;
                    let drag_items: Vec<(String, super::BoxEntry)> =
                        if let Some(bak) = self.reorder_backup.as_ref() {
                            self.entries = bak.prev_entries.clone();
                            self.entries
                                .iter()
                                .filter(|e| bak.moving_norms.contains(&e.norm_target))
                                .map(|e| (self.id.clone(), e.clone()))
                                .collect()
                        } else if let Some(ent) = self.entries.get(entry_idx).cloned() {
                            vec![(self.id.clone(), ent)]
                        } else {
                            Vec::new()
                        };
                    if let Some((_, first)) = drag_items.first() {
                        let first_target = first.target.clone();
                        let first_name = first.name.clone();
                        self.cross_drag_items = drag_items;
                        self.drag = DragAction::CrossDrag;
                        self.render(gpu, icons, cfg);
                        return BoxMouseMoveOutcome::CrossDragUpdate {
                            cursor: cur,
                            dpi: self.dpi,
                            target: first_target,
                            name: first_name,
                        };
                    }
                    self.drag = DragAction::None;
                    self.reorder_backup = None;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.render(gpu, icons, cfg);
                    return BoxMouseMoveOutcome::None;
                }

                let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
                let win_h = self.win_h as f32;
                let edge_zone = scale_f32(22.0, self.dpi);
                let prev_scroll = self.scroll_y;
                let mut at_scroll_edge = false;
                if self.max_scroll > 1.0 {
                    if y >= hh && y < hh + edge_zone && self.scroll_y > 0.0 {
                        at_scroll_edge = true;
                        self.scroll_y = (self.scroll_y - scale_f32(10.0, self.dpi)).max(0.0);
                    } else if y > win_h - edge_zone && y <= win_h && self.scroll_y < self.max_scroll
                    {
                        at_scroll_edge = true;
                        self.scroll_y =
                            (self.scroll_y + scale_f32(10.0, self.dpi)).min(self.max_scroll);
                    }
                }
                if at_scroll_edge {
                    self.start_auto_scroll_timer();
                } else {
                    self.stop_auto_scroll_timer();
                }

                let mut order_changed_this_step = false;
                if self.entries.len() > 1 {
                    if let Some(target_idx) = self.find_reorder_target(x, y, cfg.view_mode) {
                        let is_multi = self
                            .reorder_backup
                            .as_ref()
                            .is_some_and(|b| b.moving_norms.len() > 1);
                        if is_multi {
                            if let Some(bak) = self.reorder_backup.as_ref() {
                                if reorder_group_preserving_relative_order(
                                    &mut self.entries,
                                    &bak.moving_norms,
                                    target_idx,
                                ) {
                                    moved = true;
                                    order_changed_this_step = true;
                                    let anchor_norm = crate::util::normalize_path(&bak.anchor_target);
                                    if let Some(pos) =
                                        self.entries.iter().position(|e| e.norm_target == anchor_norm)
                                    {
                                        entry_idx = pos;
                                    }
                                }
                            }
                        } else if target_idx != entry_idx
                            && target_idx < self.entries.len()
                            && reorder_vec_item(&mut self.entries, entry_idx, target_idx)
                        {
                            entry_idx = target_idx;
                            moved = true;
                            order_changed_this_step = true;
                            if let Some(ent) = self.entries.get(entry_idx) {
                                self.primary_selected = Some(ent.norm_target.clone());
                            }
                        }
                    }
                }

                self.drag = DragAction::ReorderItem {
                    entry_idx,
                    cur_x: x,
                    cur_y: y,
                    moved,
                };
                if order_changed_this_step
                    || (self.scroll_y - prev_scroll).abs() > 0.01
                    || self.should_render_drag_frame()
                {
                    self.render(gpu, icons, cfg);
                }
                return BoxMouseMoveOutcome::None;
            }
            DragAction::CrossDrag => {
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let inside_source =
                    cur.x >= wr.left && cur.x <= wr.right && cur.y >= wr.top && cur.y <= wr.bottom;
                if inside_source {
                    let anchor_norm = self
                        .reorder_backup
                        .as_ref()
                        .map(|b| crate::util::normalize_path(&b.anchor_target));
                    self.cross_drag_items.clear();
                    if let Some(an) = anchor_norm {
                        if let Some(entry_idx) =
                            self.entries.iter().position(|e| e.norm_target == an)
                        {
                            self.drag = DragAction::ReorderItem {
                                entry_idx,
                                cur_x: x,
                                cur_y: y,
                                moved: false,
                            };
                            self.render(gpu, icons, cfg);
                            return BoxMouseMoveOutcome::BackToSourceBox;
                        }
                    }
                    self.drag = DragAction::None;
                    self.reorder_backup = None;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.render(gpu, icons, cfg);
                    return BoxMouseMoveOutcome::BackToSourceBox;
                }
                if let Some((_, first)) = self.cross_drag_items.first() {
                    return BoxMouseMoveOutcome::CrossDragUpdate {
                        cursor: cur,
                        dpi: self.dpi,
                        target: first.target.clone(),
                        name: first.name.clone(),
                    };
                }
                return BoxMouseMoveOutcome::None;
            }
            DragAction::None => {}
        }

        let new_sb_hov = self.hit_scrollbar_track(x, y, cfg.collapsed);
        let on_resize_edge = !new_sb_hov && !self.hit_edge(x, y, cfg).is_none();
        let new_btn = self.hit_header_btn(x, y, cfg);
        let new_item = if !new_sb_hov && !on_resize_edge && new_btn == HeaderBtn::None {
            self.hit_item(x, y, cfg.collapsed)
        } else {
            None
        };

        if entered
            || new_btn != self.hovered_btn
            || new_item != self.hovered_idx
            || new_sb_hov != self.scrollbar_hovered
        {
            self.hovered_btn = new_btn;
            self.hovered_idx = new_item;
            self.scrollbar_hovered = new_sb_hov;
            self.render(gpu, icons, cfg);
        }
        BoxMouseMoveOutcome::None
    }

    pub fn on_mouse_leave(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) {
        let was_in = self.mouse_in;
        self.mouse_in = false;
        let had_hov = self.hovered_btn != HeaderBtn::None
            || self.hovered_idx.is_some()
            || self.scrollbar_hovered;
        self.hovered_btn = HeaderBtn::None;
        self.hovered_idx = None;
        self.scrollbar_hovered = false;
        if was_in || had_hov {
            self.render(gpu, icons, cfg);
        }
    }

    pub fn on_wheel(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        delta: i16,
        cfg: &DesktopBoxConfig,
    ) {
        if cfg.collapsed || self.max_scroll <= 0.0 {
            return;
        }
        let step = scale_f32(40.0, self.dpi);
        let dir = -(delta as f32 / 120.0);
        let next = (self.scroll_y + dir * step).clamp(0.0, self.max_scroll);
        // 支持高精度触控板微小 delta 累加，不再吞掉 <0.5px 的滚动步进
        if (next - self.scroll_y).abs() > 0.01 {
            self.scroll_y = next;
            self.render(gpu, icons, cfg);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_left_down(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        x: f32,
        y: f32,
        cfg: &mut DesktopBoxConfig,
        ctrl_held: bool,
        shift_held: bool,
    ) -> (BoxLeftDownAction, bool) {
        match self.hit_header_btn(x, y, cfg) {
            HeaderBtn::NewItem => {
                self.clear_selection(gpu, icons, cfg);
                if let Some(dir) = Self::target_dir_for_ops(cfg) {
                    let mut wr = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(self.hwnd, &mut wr);
                    }
                    let br = self.new_item_btn_rect(self.win_w as f32);
                    let pt = POINT {
                        x: wr.left + br.left.round() as i32,
                        y: wr.top + br.bottom.round() as i32 + scale_i32(4, self.dpi),
                    };
                    return (
                        BoxLeftDownAction::OpenNewItemMenu {
                            target_dir: dir,
                            screen_pt: pt,
                        },
                        false,
                    );
                }
            }
            HeaderBtn::ToggleView => {
                self.clear_selection_state();
                cfg.view_mode = match cfg.view_mode {
                    ViewMode::Grid => ViewMode::List,
                    ViewMode::List => ViewMode::Grid,
                };
                self.scroll_y = 0.0;
                self.render(gpu, icons, cfg);
                return (BoxLeftDownAction::None, true);
            }
            HeaderBtn::Collapse => {
                self.clear_selection_state();
                cfg.collapsed = !cfg.collapsed;
                self.apply_geometry_from_config(gpu, cfg);
                self.render(gpu, icons, cfg);
                return (BoxLeftDownAction::None, true);
            }
            HeaderBtn::Menu => {
                self.clear_selection(gpu, icons, cfg);
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let br = self.menu_btn_rect(self.win_w as f32);
                let anchor_pt = POINT {
                    x: wr.left + br.left.round() as i32,
                    y: wr.top + br.bottom.round() as i32 + scale_i32(4, self.dpi),
                };
                return (BoxLeftDownAction::OpenMenu { anchor_pt }, false);
            }
            HeaderBtn::None => {}
        }

        // 支持直接按住滚动条滑块/轨道拖动滚动
        if self.hit_scrollbar_track(x, y, cfg.collapsed) {
            self.clear_selection(gpu, icons, cfg);
            let thumb = self.scrollbar_thumb_rect(self.win_w as f32, self.win_h as f32);
            if y < thumb.top || y > thumb.bottom {
                let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
                let content_top = hh + scale_f32(2.0, self.dpi);
                let content_bottom = self.win_h as f32 - scale_f32(6.0, self.dpi);
                let content_h = (content_bottom - content_top).max(1.0);
                let thumb_h = (thumb.bottom - thumb.top).max(scale_f32(24.0, self.dpi));
                let track_h = (content_h - thumb_h).max(1.0);
                self.scroll_y = (((y - content_top - thumb_h * 0.5) / track_h) * self.max_scroll)
                    .clamp(0.0, self.max_scroll);
            }
            unsafe {
                SetCapture(self.hwnd);
            }
            self.drag = DragAction::ScrollbarDrag {
                start_y: y,
                start_scroll: self.scroll_y,
            };
            self.render(gpu, icons, cfg);
            return (BoxLeftDownAction::None, false);
        }

        let resize_edge = self.hit_edge(x, y, cfg);
        if !resize_edge.is_none() {
            self.clear_selection(gpu, icons, cfg);
            let mut cur = POINT::default();
            let mut rect = RECT::default();
            unsafe {
                let _ = GetCursorPos(&mut cur);
                let _ = GetWindowRect(self.hwnd, &mut rect);
                SetCapture(self.hwnd);
            }
            self.drag = DragAction::ResizeWindow {
                edge: resize_edge,
                start_cursor_x: cur.x,
                start_cursor_y: cur.y,
                start_rect: rect,
            };
            return (BoxLeftDownAction::None, false);
        }

        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        if y <= hh {
            self.clear_selection(gpu, icons, cfg);
            let mut cur = POINT::default();
            let mut rect = RECT::default();
            unsafe {
                let _ = GetCursorPos(&mut cur);
                let _ = GetWindowRect(self.hwnd, &mut rect);
                SetCapture(self.hwnd);
            }
            self.drag = DragAction::MoveWindow {
                start_cursor_x: cur.x,
                start_cursor_y: cur.y,
                start_win_x: rect.left,
                start_win_y: rect.top,
            };
            return (BoxLeftDownAction::None, false);
        }

        let hit = self.hit_item(x, y, cfg.collapsed);
        self.pending_collapse_single = None;
        if let Some(idx) = hit {
            if let Some(norm) = self.entries.get(idx).map(|e| e.norm_target.clone()) {
                if shift_held {
                    let mut range = compute_shift_range_selection(
                        &self.entries,
                        self.selection_anchor.as_deref(),
                        idx,
                    );
                    if ctrl_held {
                        self.selected_targets.extend(range.drain());
                    } else {
                        self.selected_targets = range;
                    }
                    self.primary_selected = Some(norm.clone());
                    if self.selection_anchor.is_none() {
                        self.selection_anchor = Some(norm);
                    }
                    self.pending_drag_target = None;
                    self.render(gpu, icons, cfg);
                } else if ctrl_held {
                    if self.selected_targets.contains(&norm) {
                        self.selected_targets.remove(&norm);
                        if self.primary_selected.as_deref() == Some(norm.as_str()) {
                            self.primary_selected = self
                                .entries
                                .iter()
                                .find(|e| self.selected_targets.contains(&e.norm_target))
                                .map(|e| e.norm_target.clone());
                        }
                    } else {
                        self.selected_targets.insert(norm.clone());
                        self.primary_selected = Some(norm.clone());
                        self.selection_anchor = Some(norm);
                    }
                    // Ctrl+点击专注勾选/反选，不启动项拖拽，避免手抖把自动排序格误转为手动排序
                    self.pending_drag_target = None;
                    self.render(gpu, icons, cfg);
                } else {
                    if self.selected_targets.contains(&norm) && self.selected_targets.len() > 1 {
                        // 点击多选中的某项时不立即清空其它项，方便直接整体拖拽；若未拖拽松手则收拢为单项
                        self.pending_collapse_single = Some(norm.clone());
                        self.primary_selected = Some(norm.clone());
                    } else {
                        self.set_single_selection(norm.clone());
                        self.render(gpu, icons, cfg);
                    }
                    self.pending_drag_target = Some(norm);
                    self.drag = DragAction::PendingItemDrag {
                        entry_idx: idx,
                        start_x: x,
                        start_y: y,
                    };
                }
            }
        } else {
            self.pending_drag_target = None;
            if !cfg.collapsed {
                if ctrl_held {
                    self.marquee_base = self.selected_targets.clone();
                } else {
                    self.marquee_base.clear();
                    self.clear_selection_state();
                }
                self.drag = DragAction::MarqueeSelect {
                    start_x: x,
                    start_content_y: y + self.scroll_y,
                    cur_x: x,
                    cur_y: y,
                };
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.render(gpu, icons, cfg);
            }
        }
        (BoxLeftDownAction::None, false)
    }

    pub fn on_left_up(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &mut DesktopBoxConfig,
        committed: bool,
    ) -> bool {
        if self.drag == DragAction::None {
            return false;
        }
        let prev = self.drag;
        self.drag = DragAction::None;
        self.pending_drag_target = None;
        self.cross_drag_ext_since = None;
        self.stop_auto_scroll_timer();

        if matches!(prev, DragAction::PendingItemDrag { .. }) {
            if let Some(norm) = self.pending_collapse_single.take() {
                if committed {
                    self.set_single_selection(norm);
                    self.render(gpu, icons, cfg);
                }
            }
            return false;
        }

        unsafe {
            let _ = ReleaseCapture();
        }

        if matches!(prev, DragAction::MarqueeSelect { .. }) {
            self.marquee_base.clear();
            self.render(gpu, icons, cfg);
            return false;
        }

        if matches!(prev, DragAction::ScrollbarDrag { .. }) {
            self.render(gpu, icons, cfg);
            return false;
        }

        if matches!(prev, DragAction::CrossDrag) {
            self.cross_drag_items.clear();
            if let Some(b) = self.reorder_backup.take() {
                self.entries = b.prev_entries;
            }
            self.render(gpu, icons, cfg);
            return false;
        }

        if let DragAction::ReorderItem { moved, .. } = prev {
            let bak = self.reorder_backup.take();
            if committed && moved {
                self.freeze_current_order_as_manual(cfg);
                self.render(gpu, icons, cfg);
                return true;
            } else {
                if !committed {
                    if let Some(b) = bak {
                        self.entries = b.prev_entries;
                    }
                }
                self.render(gpu, icons, cfg);
                return false;
            }
        }

        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut rect).is_err() {
                return false;
            }
        }

        match prev {
            DragAction::MoveWindow {
                start_win_x,
                start_win_y,
                ..
            } => {
                if !committed {
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            start_win_x,
                            start_win_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    return false;
                }
                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                let nx = rect
                    .left
                    .clamp(rc_mon.left, (rc_mon.right - w).max(rc_mon.left));
                let ny = rect
                    .top
                    .clamp(rc_mon.top, (safe_bottom - h).max(rc_mon.top));

                if nx != rect.left || ny != rect.top {
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            nx,
                            ny,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                }
                let mut dip_x = unscale_i32(nx, self.dpi);
                let mut dip_y = unscale_i32(ny, self.dpi);
                if nx + w >= rc_mon.right {
                    dip_x = (unscale_i32(rc_mon.right, self.dpi) - cfg.width.max(MIN_BOX_WIDTH_DIP))
                        .max(unscale_i32(rc_mon.left, self.dpi));
                }
                if !cfg.collapsed && ny + h >= safe_bottom {
                    dip_y = (unscale_i32(safe_bottom, self.dpi) - cfg.height.max(110))
                        .max(unscale_i32(rc_mon.top, self.dpi));
                }
                if cfg.x == dip_x && cfg.y == dip_y {
                    return false;
                }
                cfg.x = dip_x;
                cfg.y = dip_y;
                true
            }
            DragAction::ResizeWindow { start_rect, .. } => {
                if !committed {
                    let sw = (start_rect.right - start_rect.left).max(2);
                    let sh = (start_rect.bottom - start_rect.top).max(2);
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_BOTTOM,
                            start_rect.left,
                            start_rect.top,
                            sw,
                            sh,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                    self.win_w = sw as u32;
                    self.win_h = sh as u32;
                    if let Some(s) = self.surface.as_mut() {
                        let _ = s.resize(gpu, self.win_w, self.win_h);
                    }
                    self.render(gpu, icons, cfg);
                    return false;
                }
                let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                // 节流期间可能跳过了最后一帧 SwapChain resize，松手时务必补绘最终尺寸帧
                self.win_w = w.max(2) as u32;
                self.win_h = h.max(2) as u32;
                if let Some(s) = self.surface.as_mut() {
                    if s.width != self.win_w || s.height != self.win_h {
                        let _ = s.resize(gpu, self.win_w, self.win_h);
                    }
                }
                self.render(gpu, icons, cfg);

                let dip_w = unscale_i32(w, self.dpi).max(MIN_BOX_WIDTH_DIP);
                let mut dip_x = unscale_i32(rect.left, self.dpi);
                if rect.right >= rc_mon.right {
                    dip_x = (unscale_i32(rc_mon.right, self.dpi) - dip_w)
                        .max(unscale_i32(rc_mon.left, self.dpi));
                }
                let mut changed = cfg.x != dip_x || cfg.width != dip_w;
                cfg.x = dip_x;
                cfg.width = dip_w;
                if !cfg.collapsed {
                    let dip_h = unscale_i32(h, self.dpi).max(110);
                    let mut dip_y = unscale_i32(rect.top, self.dpi);
                    if rect.bottom >= safe_bottom {
                        dip_y = (unscale_i32(safe_bottom, self.dpi) - dip_h)
                            .max(unscale_i32(rc_mon.top, self.dpi));
                    }
                    if cfg.y != dip_y || cfg.height != dip_h {
                        changed = true;
                    }
                    cfg.y = dip_y;
                    cfg.height = dip_h;
                }
                changed
            }
            _ => false,
        }
    }

    pub fn on_left_dblclick(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        x: f32,
        y: f32,
        cfg: &mut DesktopBoxConfig,
    ) -> (BoxDblClickAction, bool) {
        self.drag = DragAction::None;
        if self.hit_header_btn(x, y, cfg) != HeaderBtn::None {
            return (BoxDblClickAction::None, false);
        }
        if !self.hit_edge(x, y, cfg).is_none() || self.hit_scrollbar_track(x, y, cfg.collapsed) {
            return (BoxDblClickAction::None, false);
        }

        if Self::point_in_rect(x, y, self.title_hit_rect) {
            if let Some(screen_rect) = self.inline_title_rename_rect() {
                return (
                    BoxDblClickAction::InlineRenameTitle {
                        box_id: self.id.clone(),
                        cur_title: cfg.title.clone(),
                        screen_rect,
                    },
                    false,
                );
            }
        }

        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        if y <= hh {
            cfg.collapsed = !cfg.collapsed;
            self.apply_geometry_from_config(gpu, cfg);
            self.render(gpu, icons, cfg);
            return (BoxDblClickAction::None, true);
        }

        if let Some(idx) = self.hit_item(x, y, cfg.collapsed) {
            if let Some(target) = self.entries.get(idx).map(|e| e.target.clone()) {
                self.clear_selection(gpu, icons, cfg);
                return (BoxDblClickAction::OpenTarget(target), false);
            }
        }
        (BoxDblClickAction::None, false)
    }
}
