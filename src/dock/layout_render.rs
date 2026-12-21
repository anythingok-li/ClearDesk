use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

use crate::config::{AppConfig, DockPositionMode};
use crate::d2d::{FrameCanvas, GpuContext, Rgba};
use crate::win32::{primary_monitor_taskbar_metrics, scale_f32, scale_i32};

use super::{DockDragState, DockItem, DockLayoutMetrics, DockWindow};

/// 纯几何计算：按当前位置模式计算 Dock 窗口左上角 `(x, target_y)` 并钳位在显示器范围内
/// - `fixed_bottom`: 始终预留任务栏高度后的稳定底边（避免自动隐藏任务栏弹出遮挡）
/// - `safe_bottom`: 实时避让底边（随自动隐藏任务栏隐藏/弹出变化）
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_dock_origin(
    rc_mon: RECT,
    fixed_bottom: i32,
    safe_bottom: i32,
    win_w: i32,
    win_h: i32,
    gap_px: i32,
    mode: DockPositionMode,
    custom_px: Option<(i32, i32)>,
) -> (i32, f32) {
    let center_x = rc_mon.left + ((rc_mon.right - rc_mon.left) - win_w) / 2;
    let max_x = (rc_mon.right - win_w).max(rc_mon.left);
    let max_y = (rc_mon.bottom - win_h).max(rc_mon.top);
    match mode {
        DockPositionMode::FollowTaskbar => {
            let y = (safe_bottom - win_h - gap_px).clamp(rc_mon.top, max_y);
            (center_x.clamp(rc_mon.left, max_x), y as f32)
        }
        DockPositionMode::FixedBottom => {
            let y = (fixed_bottom - win_h - gap_px).clamp(rc_mon.top, max_y);
            (center_x.clamp(rc_mon.left, max_x), y as f32)
        }
        DockPositionMode::Custom => {
            if let Some((cx, cy)) = custom_px {
                (cx.clamp(rc_mon.left, max_x), cy.clamp(rc_mon.top, max_y) as f32)
            } else {
                let y = (safe_bottom - win_h - gap_px).clamp(rc_mon.top, max_y);
                (center_x.clamp(rc_mon.left, max_x), y as f32)
            }
        }
    }
}

impl DockWindow {
    /// 模式切换或重置时立即到位（同步 `cur_y = target_y` 并移动窗口，不滞留在旧位置）
    pub fn snap_to_target_layout(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        self.y_initialized = false;
        self.relayout_and_render(gpu, cfg);
    }

    pub fn relayout_and_render(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        if !self.visible || self.fullscreen_active {
            return;
        }
        let (rc_mon, work_bottom, safe_bottom, popped) = primary_monitor_taskbar_metrics();
        if popped != self.taskbar_popped_now {
            self.taskbar_popped_now = popped;
        }

        let mon_w = (rc_mon.right - rc_mon.left).clamp(320, 8192) as f32;
        let max_win_w = (mon_w * 0.88).max(scale_f32(260.0, self.dpi)).min(mon_w);
        let max_scale = Self::effective_hover_scale(cfg);

        let mut base_icon = scale_f32(cfg.dock.icon_size.clamp(28.0, 56.0), self.dpi);
        let mut spacing = scale_f32(cfg.dock.icon_spacing.clamp(4.0, 18.0), self.dpi);
        let glow_pad = scale_f32(5.0, self.dpi);
        let sep_w = scale_f32(14.0, self.dpi);

        let calc_static_w = |b_icon: f32, sp: f32, sep: f32, count: usize, sep_after: Option<usize>| {
            if count == 0 {
                return 0.0;
            }
            let mut w = count as f32 * b_icon + (count.saturating_sub(1)) as f32 * sp;
            if sep_after.is_some() {
                w += sep;
            }
            w
        };

        let mut pad_x = scale_f32(12.0, self.dpi) + base_icon * (max_scale - 1.0) * 0.5 + glow_pad;
        let mut content_w = if self.items.is_empty() {
            scale_f32(220.0, self.dpi)
        } else {
            calc_static_w(base_icon, spacing, sep_w, self.items.len(), self.separator_after)
        };

        if content_w + pad_x * 2.0 > max_win_w && !self.items.is_empty() {
            let ratio = ((max_win_w - pad_x * 2.0) / content_w).clamp(0.55, 1.0);
            base_icon *= ratio;
            spacing *= ratio;
            pad_x = scale_f32(12.0, self.dpi) + base_icon * (max_scale - 1.0) * 0.5 + glow_pad;
            content_w =
                calc_static_w(base_icon, spacing, sep_w, self.items.len(), self.separator_after);
        }

        let max_lift = (max_scale - 1.0) * scale_f32(18.0, self.dpi);
        let top_clearance =
            base_icon * max_scale * 0.5 + max_lift + glow_pad + scale_f32(4.0, self.dpi);
        let bottom_clearance = base_icon * 0.5 + scale_f32(14.0, self.dpi);
        let center_y = top_clearance;
        let panel_top = (center_y - base_icon * 0.5 - scale_f32(8.0, self.dpi)).max(0.0);

        let win_w = (content_w + pad_x * 2.0).ceil().clamp(2.0, mon_w) as i32;
        let win_h = (top_clearance + bottom_clearance).ceil().max(2.0) as i32;

        let gap_px = scale_i32(cfg.dock.bottom_gap, self.dpi);
        let custom_px = cfg
            .dock
            .custom_x
            .zip(cfg.dock.custom_y)
            .map(|(cx, cy)| (scale_i32(cx, self.dpi), scale_i32(cy, self.dpi)));
        let (x, new_target_y) = compute_dock_origin(
            rc_mon,
            work_bottom,
            safe_bottom,
            win_w,
            win_h,
            gap_px,
            cfg.dock.position_mode,
            custom_px,
        );
        let dragging_panel = matches!(self.drag, Some(DockDragState::Panel { .. }));
        let snap_y = !self.y_initialized
            || (!dragging_panel && cfg.dock.position_mode != DockPositionMode::FollowTaskbar);
        let pos_changed = self.win_x != x || (snap_y && (self.cur_y - new_target_y).abs() > 0.5);
        if !dragging_panel {
            self.target_y = new_target_y;
            if snap_y {
                self.cur_y = new_target_y;
                self.y_initialized = true;
            }
        }

        let final_x = if dragging_panel { self.win_x } else { x };
        let geom_changed =
            self.win_x != final_x || self.win_w != win_w || self.win_h != win_h || (!dragging_panel && pos_changed);
        self.win_x = final_x;
        self.win_w = win_w;
        self.win_h = win_h;
        self.layout = DockLayoutMetrics {
            win_w: win_w as f32,
            win_h: win_h as f32,
            base_icon,
            spacing,
            sep_w,
            max_scale,
            center_y,
            panel_top,
        };

        self.item_rects.clear();
        let mut slot_x = ((win_w as f32 - content_w) * 0.5).max(pad_x);
        let slot_top = center_y - base_icon * 0.5;
        let slot_bottom = slot_top + base_icon;
        for i in 0..self.items.len() {
            self.item_rects.push(D2D_RECT_F {
                left: slot_x,
                top: slot_top,
                right: slot_x + base_icon,
                bottom: slot_bottom,
            });
            slot_x += base_icon + spacing;
            if self.separator_after == Some(i) {
                slot_x += sep_w;
            }
        }

        if geom_changed {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    self.win_x,
                    self.cur_y.round() as i32,
                    win_w,
                    win_h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            self.ensure_surface(gpu, win_w as u32, win_h as u32);
        }

        self.render_frame(gpu, cfg);
    }

    pub fn render_frame(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        if !self.visible || self.fullscreen_active {
            return;
        }
        let m = self.layout;
        if m.win_w <= 1.0 || m.win_h <= 1.0 {
            return;
        }
        self.ensure_surface(gpu, m.win_w as u32, m.win_h as u32);
        let Some(surface) = self.surface.as_ref() else {
            return;
        };

        let active_drag = self.drag.as_ref().and_then(|d| match d {
            DockDragState::Icon {
                pinned_index,
                cur_screen_x,
                cur_screen_y,
                active: true,
                tear_off_ready,
                ..
            } => Some((*pinned_index, *cur_screen_x, *cur_screen_y, *tear_off_ready)),
            _ => None,
        });
        let position_unlocked = !cfg.dock.position_locked;
        let pin_count = self.pinned_count();
        let dpi = self.dpi;
        let glow_pad = scale_f32(5.0, dpi);
        let separator_after = self.separator_after;
        let items = &self.items;
        let item_rects = &self.item_rects;
        let empty_fmt = &self.empty_fmt;
        let bg_opacity = cfg.dock.bg_opacity;
        let win_x = self.win_x;

        let top_idx: Option<usize> = if active_drag.is_some() {
            None
        } else {
            self.hovered_idx.or_else(|| {
                items
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| {
                        a.cur_scale
                            .partial_cmp(&b.cur_scale)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .filter(|(_, it)| it.cur_scale > 1.005)
                    .map(|(i, _)| i)
            })
        };

        surface.draw_frame(gpu, |canvas| {
            canvas.draw_glass_panel_opacity_in_rect(
                D2D_RECT_F {
                    left: 0.0,
                    top: m.panel_top,
                    right: m.win_w,
                    bottom: m.win_h,
                },
                dpi,
                bg_opacity,
                false,
            );

            if let Some(sep_i) = separator_after {
                if let Some(r) = item_rects.get(sep_i) {
                    let sx = r.right + m.spacing * 0.5 + m.sep_w * 0.5;
                    let panel_h = (m.win_h - m.panel_top).max(16.0);
                    canvas.draw_line_round(
                        sx,
                        m.panel_top + panel_h * 0.24,
                        sx,
                        m.panel_top + panel_h * 0.76,
                        scale_f32(1.2, dpi),
                        Rgba::white(0.34),
                    );
                }
            }

            let draw_one_item = |canvas: &FrameCanvas<'_>,
                                 i: usize,
                                 it: &DockItem,
                                 slot_rect: D2D_RECT_F| {
                let slot_cx = (slot_rect.left + slot_rect.right) * 0.5;
                let sz = m.base_icon * it.cur_scale;
                let lift = (it.cur_scale - 1.0) * scale_f32(18.0, dpi);
                let top = m.center_y - sz * 0.5 - lift;
                let rect = D2D_RECT_F {
                    left: slot_cx - sz * 0.5,
                    top,
                    right: slot_cx + sz * 0.5,
                    bottom: top + sz,
                };

                let is_drag_slot = active_drag.map(|(di, _, _, _)| di == i).unwrap_or(false);
                let is_tear_off_slot = active_drag
                    .map(|(di, _, _, tear)| di == i && tear)
                    .unwrap_or(false);

                if is_drag_slot && !is_tear_off_slot {
                    canvas.fill_rounded_rect(slot_rect, scale_f32(10.0, dpi), Rgba::white(0.10));
                    canvas.draw_rounded_rect(
                        slot_rect,
                        scale_f32(10.0, dpi),
                        scale_f32(1.0, dpi),
                        Rgba::white(0.22),
                    );
                } else {
                    let hover_t = if active_drag.is_none() {
                        ((it.cur_scale - 1.0) / (m.max_scale - 1.0).max(0.01)).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    if hover_t > 0.01 {
                        let g_rect = D2D_RECT_F {
                            left: rect.left - glow_pad,
                            top: rect.top - glow_pad,
                            right: rect.right + glow_pad,
                            bottom: rect.bottom + glow_pad,
                        };
                        let g_rad = scale_f32(10.0, dpi);
                        canvas.fill_rounded_rect(g_rect, g_rad, Rgba::white(0.24 * hover_t));
                        canvas.fill_rounded_rect(
                            g_rect,
                            g_rad,
                            Rgba::new(0.48, 0.78, 1.0, 0.14 * hover_t),
                        );
                        canvas.draw_rounded_rect(
                            g_rect,
                            g_rad,
                            scale_f32(1.0, dpi),
                            Rgba::white(0.54 * hover_t),
                        );
                    }

                    let (draw_rect, draw_alpha) = if is_tear_off_slot {
                        let shrink = sz * 0.10;
                        (
                            D2D_RECT_F {
                                left: rect.left + shrink,
                                top: rect.top + shrink,
                                right: rect.right - shrink,
                                bottom: rect.bottom - shrink,
                            },
                            0.26f32,
                        )
                    } else {
                        (rect, 1.0f32)
                    };

                    if let Some(bmp) = it.icon.as_ref() {
                        // 静止图标用 LINEAR，放大动画期自动升级 HIGH_QUALITY_CUBIC 兼顾画质与能效
                        canvas.draw_bitmap(bmp, draw_rect, draw_alpha, it.cur_scale > 1.02);
                    } else {
                        canvas.fill_rounded_rect(
                            draw_rect,
                            scale_f32(8.0, dpi),
                            Rgba::new(0.28, 0.54, 0.92, 0.85 * draw_alpha),
                        );
                    }
                }

                if it.is_running() && (!is_drag_slot || is_tear_off_slot) {
                    let dot_y = m.win_h - scale_f32(5.2, dpi);
                    let dot_alpha = if is_tear_off_slot { 0.30 } else { 1.0 };
                    if it.has_foreground() {
                        let bar_w = scale_f32(14.0, dpi);
                        let bar_h = scale_f32(3.0, dpi);
                        canvas.fill_rounded_rect(
                            D2D_RECT_F {
                                left: slot_cx - bar_w * 0.5,
                                top: dot_y - bar_h * 0.5,
                                right: slot_cx + bar_w * 0.5,
                                bottom: dot_y + bar_h * 0.5,
                            },
                            bar_h * 0.5,
                            Rgba::new(0.38, 0.78, 1.0, dot_alpha),
                        );
                    } else if it.windows.len() > 1 {
                        let r = scale_f32(2.2, dpi);
                        let off = scale_f32(3.6, dpi);
                        let c = Rgba::new(0.94, 0.96, 1.0, 0.90 * dot_alpha);
                        canvas.fill_circle(slot_cx - off, dot_y, r, c);
                        canvas.fill_circle(slot_cx + off, dot_y, r, c);
                    } else {
                        let r = scale_f32(2.2, dpi);
                        canvas.fill_circle(
                            slot_cx,
                            dot_y,
                            r,
                            Rgba::new(0.94, 0.96, 1.0, 0.88 * dot_alpha),
                        );
                    }
                }
            };

            for (i, it) in items.iter().enumerate() {
                if top_idx == Some(i) {
                    continue;
                }
                if let Some(&slot_rect) = item_rects.get(i) {
                    draw_one_item(canvas, i, it, slot_rect);
                }
            }
            if let Some(ti) = top_idx {
                if let (Some(it), Some(&slot_rect)) = (items.get(ti), item_rects.get(ti)) {
                    draw_one_item(canvas, ti, it, slot_rect);
                }
            }

            if let Some((di, cur_sx, _, false)) = active_drag {
                if let Some(it) = items.get(di) {
                    if pin_count > 0 && pin_count <= item_rects.len() {
                        let min_cx = (item_rects[0].left + item_rects[0].right) * 0.5;
                        let max_cx = (item_rects[pin_count - 1].left
                            + item_rects[pin_count - 1].right)
                            * 0.5;
                        let local_cx = ((cur_sx - win_x) as f32).clamp(min_cx, max_cx);
                        let sz = m.base_icon * 1.14;
                        let lift = scale_f32(5.0, dpi);
                        let top = m.center_y - sz * 0.5 - lift;
                        let d_rect = D2D_RECT_F {
                            left: local_cx - sz * 0.5,
                            top,
                            right: local_cx + sz * 0.5,
                            bottom: top + sz,
                        };
                        let d_glow = scale_f32(4.0, dpi);
                        let g_rect = D2D_RECT_F {
                            left: d_rect.left - d_glow,
                            top: d_rect.top - d_glow,
                            right: d_rect.right + d_glow,
                            bottom: d_rect.bottom + d_glow,
                        };
                        canvas.fill_rounded_rect(g_rect, scale_f32(10.0, dpi), Rgba::white(0.24));
                        canvas.draw_rounded_rect(
                            g_rect,
                            scale_f32(10.0, dpi),
                            scale_f32(1.0, dpi),
                            Rgba::white(0.44),
                        );
                        if let Some(bmp) = it.icon.as_ref() {
                            canvas.draw_bitmap(bmp, d_rect, 0.96, true);
                        } else {
                            canvas.fill_rounded_rect(
                                d_rect,
                                scale_f32(8.0, dpi),
                                Rgba::new(0.28, 0.54, 0.92, 0.92),
                            );
                        }
                    }
                }
            }

            if items.is_empty() {
                canvas.draw_text_shadowed(
                    "拖入桌面快捷方式或应用到此处",
                    empty_fmt,
                    D2D_RECT_F {
                        left: 8.0,
                        top: m.panel_top,
                        right: m.win_w - 8.0,
                        bottom: m.win_h,
                    },
                    dpi,
                    Rgba::new(0.92, 0.95, 1.0, 0.90),
                );
            }

            if position_unlocked {
                let inset = scale_f32(1.5, dpi);
                let hint_rect = D2D_RECT_F {
                    left: inset,
                    top: m.panel_top + inset,
                    right: (m.win_w - inset).max(inset + 1.0),
                    bottom: (m.win_h - inset).max(m.panel_top + inset + 1.0),
                };
                let rad = scale_f32(12.0, dpi);
                canvas.fill_rounded_rect(hint_rect, rad, Rgba::new(0.38, 0.72, 1.0, 0.14));
                canvas.draw_dashed_rounded_rect(
                    hint_rect,
                    rad,
                    scale_f32(1.5, dpi),
                    Rgba::new(0.64, 0.85, 1.0, 0.90),
                );
            }
        });

        if position_unlocked || self.context_menu_open || self.fullscreen_active {
            self.tooltip.hide();
            return;
        }

        // Tooltip 跟随（文本/危险态未变时内部仅 move_to，零重绘）
        if let Some((di, cur_sx, cur_sy, true)) = active_drag {
            if let Some(item) = self.items.get(di) {
                let tip_text = format!("松手取消固定「{}」", item.label);
                self.tooltip.show_at(
                    gpu,
                    &tip_text,
                    cur_sx,
                    cur_sy - scale_i32(14, self.dpi),
                    self.dpi,
                    true,
                );
                return;
            }
        }

        if active_drag.is_none() && self.visible && self.mouse_in {
            self.sync_tooltip_position(gpu);
            return;
        }
        self.tooltip.hide();
    }

    pub(super) fn sync_tooltip_position(&mut self, gpu: &GpuContext) {
        if self.context_menu_open || self.fullscreen_active || !self.visible || !self.mouse_in {
            self.tooltip.hide();
            return;
        }
        let m = self.layout;
        let glow_pad = scale_f32(5.0, self.dpi);
        if let Some(hi) = self.hovered_idx {
            if let (Some(item), Some(rect)) = (self.items.get(hi), self.item_rects.get(hi)) {
                let screen_cx = self.win_x + ((rect.left + rect.right) * 0.5).round() as i32;
                let sz = m.base_icon * item.cur_scale;
                let lift = (item.cur_scale - 1.0) * scale_f32(18.0, self.dpi);
                let icon_top = m.center_y - sz * 0.5 - lift - glow_pad;
                let tip_bottom = self.cur_y.round() as i32
                    + icon_top.round() as i32
                    - scale_i32(6, self.dpi);
                self.tooltip
                    .show_at(gpu, &item.label, screen_cx, tip_bottom, self.dpi, false);
                return;
            }
        }
        self.tooltip.hide();
    }
}
