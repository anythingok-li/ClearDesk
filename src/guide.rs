use windows::Win32::Foundation::{HWND, RECT};

use crate::d2d::{GpuContext, Rgba};
use crate::ui::overlay::LazyOverlayWindow;

const GUIDE_V_CLASS_NAME: &str = "RustDeskAlignGuideVClass";
const GUIDE_H_CLASS_NAME: &str = "RustDeskAlignGuideHClass";

#[derive(Clone, Copy, PartialEq)]
pub struct GuideLine {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// 拖动格子/时钟/自由图标时按需创建的对齐辅助线浮层：
/// 拆分为独立垂直细条与水平细条双浮层，双向磁吸时 4K 显存从 ~43MB 骤降至 <0.3MB，
/// 且隐藏后延迟至空闲再回收显存，彻底消除拖动期间反复重建巨型交换链。
pub struct AlignGuideOverlay {
    v_overlay: LazyOverlayWindow,
    h_overlay: LazyOverlayWindow,
    last_v: Vec<GuideLine>,
    last_h: Vec<GuideLine>,
}

impl AlignGuideOverlay {
    pub fn create() -> Result<Self, String> {
        Ok(Self {
            v_overlay: LazyOverlayWindow::create(GUIDE_V_CLASS_NAME, "AlignGuidesV")?,
            h_overlay: LazyOverlayWindow::create(GUIDE_H_CLASS_NAME, "AlignGuidesH")?,
            last_v: Vec::new(),
            last_h: Vec::new(),
        })
    }

    pub fn hwnds(&self) -> [HWND; 2] {
        [self.v_overlay.hwnd(), self.h_overlay.hwnd()]
    }

    fn show_strip(
        overlay: &mut LazyOverlayWindow,
        last: &mut Vec<GuideLine>,
        gpu: &GpuContext,
        lines: &[GuideLine],
        dpi: f32,
    ) {
        if lines.is_empty() {
            last.clear();
            overlay.hide();
            return;
        }

        let pad = (dpi / 96.0).max(1.0) * 6.0;
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for l in lines {
            min_x = min_x.min(l.x0).min(l.x1);
            min_y = min_y.min(l.y0).min(l.y1);
            max_x = max_x.max(l.x0).max(l.x1);
            max_y = max_y.max(l.y0).max(l.y1);
        }

        let ox = (min_x - pad).floor() as i32;
        let oy = (min_y - pad).floor() as i32;
        let w = ((max_x + pad).ceil() as i32 - ox).max(8) as u32;
        let h = ((max_y + pad).ceil() as i32 - oy).max(8) as u32;

        if overlay.is_visible() && overlay.geometry() == Some((ox, oy, w, h)) && *last == lines {
            return;
        }

        last.clear();
        last.extend_from_slice(lines);

        let stroke = (dpi / 96.0).max(1.0) * 1.4;
        let fx = ox as f32;
        let fy = oy as f32;
        let glow = Rgba::new(0.28, 0.76, 1.0, 0.28);
        let core = Rgba::new(0.42, 0.86, 1.0, 0.96);

        overlay.show_and_draw(gpu, ox, oy, w, h, |c| {
            for l in lines {
                c.draw_line_round(l.x0 - fx, l.y0 - fy, l.x1 - fx, l.y1 - fy, stroke * 2.6, glow);
                c.draw_line_round(l.x0 - fx, l.y0 - fy, l.x1 - fx, l.y1 - fy, stroke, core);
            }
        });
    }

    pub fn show_lines(&mut self, gpu: &GpuContext, lines: &[GuideLine], dpi: f32) {
        if lines.is_empty() {
            self.hide();
            return;
        }
        let mut v_lines = Vec::new();
        let mut h_lines = Vec::new();
        for &l in lines {
            if (l.x0 - l.x1).abs() <= (l.y0 - l.y1).abs() {
                v_lines.push(l);
            } else {
                h_lines.push(l);
            }
        }
        Self::show_strip(&mut self.v_overlay, &mut self.last_v, gpu, &v_lines, dpi);
        Self::show_strip(&mut self.h_overlay, &mut self.last_h, gpu, &h_lines, dpi);
    }

    pub fn hide(&mut self) {
        self.last_v.clear();
        self.last_h.clear();
        self.v_overlay.hide();
        self.h_overlay.hide();
    }

    pub fn release_surface_if_hidden(&mut self) -> bool {
        let a = self.v_overlay.release_surface_if_hidden();
        let b = self.h_overlay.release_surface_if_hidden();
        a || b
    }

    pub fn release_surface_now(&mut self) {
        self.last_v.clear();
        self.last_h.clear();
        self.v_overlay.release_surface_now();
        self.h_overlay.release_surface_now();
    }
}

/// 根据正在拖动的矩形与其他所有可见格子矩形，计算边界约束 + 磁吸对齐坐标 + 对齐辅助线
pub fn snap_box_and_guides(
    cur: RECT,
    others: &[RECT],
    bounds: RECT,
    threshold: i32,
) -> (i32, i32, Vec<GuideLine>) {
    let w = cur.right - cur.left;
    let h = cur.bottom - cur.top;

    let mut nx = cur.left.clamp(bounds.left, (bounds.right - w).max(bounds.left));
    let mut ny = cur.top.clamp(bounds.top, (bounds.bottom - h).max(bounds.top));

    let cur_l = nx;
    let cur_r = nx + w;
    let cur_cx = nx + w / 2;
    let cur_t = ny;
    let cur_b = ny + h;
    let cur_cy = ny + h / 2;

    let mut best_dx: Option<(i32, i32, i32)> = None;
    let mut best_dy: Option<(i32, i32, i32)> = None;

    for o in others {
        let o_cx = (o.left + o.right) / 2;
        let o_cy = (o.top + o.bottom) / 2;

        for (dx, line_x) in [
            (o.left - cur_l, o.left),
            (o.right - cur_r, o.right),
            (o_cx - cur_cx, o_cx),
            (o.right - cur_l, o.right),
            (o.left - cur_r, o.left),
        ] {
            let d = dx.abs();
            if d <= threshold && best_dx.map(|b| d < b.0).unwrap_or(true) {
                best_dx = Some((d, dx, line_x));
            }
        }

        for (dy, line_y) in [
            (o.top - cur_t, o.top),
            (o.bottom - cur_b, o.bottom),
            (o_cy - cur_cy, o_cy),
            (o.bottom - cur_t, o.bottom),
            (o.top - cur_b, o.top),
        ] {
            let d = dy.abs();
            if d <= threshold && best_dy.map(|b| d < b.0).unwrap_or(true) {
                best_dy = Some((d, dy, line_y));
            }
        }
    }

    let mut snapped_x_to_box = best_dx.is_some();
    let mut snapped_y_to_box = best_dy.is_some();

    for (dx, edge_x) in [(bounds.left - cur_l, bounds.left), (bounds.right - cur_r, bounds.right)] {
        let d = dx.abs();
        if d <= threshold && best_dx.map(|b| d < b.0).unwrap_or(true) {
            best_dx = Some((d, dx, edge_x));
            snapped_x_to_box = false;
        }
    }
    for (dy, edge_y) in [(bounds.top - cur_t, bounds.top), (bounds.bottom - cur_b, bounds.bottom)] {
        let d = dy.abs();
        if d <= threshold && best_dy.map(|b| d < b.0).unwrap_or(true) {
            best_dy = Some((d, dy, edge_y));
            snapped_y_to_box = false;
        }
    }

    if let Some((_, dx, _)) = best_dx {
        nx = (nx + dx).clamp(bounds.left, (bounds.right - w).max(bounds.left));
    }
    if let Some((_, dy, _)) = best_dy {
        ny = (ny + dy).clamp(bounds.top, (bounds.bottom - h).max(bounds.top));
    }

    let final_l = nx;
    let final_r = nx + w;
    let final_cx = nx + w / 2;
    let final_t = ny;
    let final_b = ny + h;
    let final_cy = ny + h / 2;

    let mut lines = Vec::new();
    let pad = ((threshold as f32) * 1.1).clamp(12.0, 32.0);

    if snapped_x_to_box {
        if let Some((_, _, line_x)) = best_dx {
            let mut min_y = final_t;
            let mut max_y = final_b;
            for o in others {
                let o_cx = (o.left + o.right) / 2;
                if o.left == line_x || o.right == line_x || o_cx == line_x {
                    min_y = min_y.min(o.top);
                    max_y = max_y.max(o.bottom);
                }
            }
            if final_l == line_x || final_r == line_x || final_cx == line_x {
                lines.push(GuideLine {
                    x0: line_x as f32,
                    y0: (min_y as f32 - pad).max(bounds.top as f32),
                    x1: line_x as f32,
                    y1: (max_y as f32 + pad).min(bounds.bottom as f32),
                });
            }
        }
    }

    if snapped_y_to_box {
        if let Some((_, _, line_y)) = best_dy {
            let mut min_x = final_l;
            let mut max_x = final_r;
            for o in others {
                let o_cy = (o.top + o.bottom) / 2;
                if o.top == line_y || o.bottom == line_y || o_cy == line_y {
                    min_x = min_x.min(o.left);
                    max_x = max_x.max(o.right);
                }
            }
            if final_t == line_y || final_b == line_y || final_cy == line_y {
                lines.push(GuideLine {
                    x0: (min_x as f32 - pad).max(bounds.left as f32),
                    y0: line_y as f32,
                    x1: (max_x as f32 + pad).min(bounds.right as f32),
                    y1: line_y as f32,
                });
            }
        }
    }

    (nx, ny, lines)
}

/// 自由图标专用磁吸：既支持与格子/图标行列对齐，又避免把两个等大自由图标同时吸附到 100% 重合叠加
pub fn snap_free_icon_and_guides(
    cur: RECT,
    box_others: &[RECT],
    icon_others: &[RECT],
    bounds: RECT,
    threshold: i32,
) -> (i32, i32, Vec<GuideLine>) {
    let w = cur.right - cur.left;
    let h = cur.bottom - cur.top;
    let mut all = Vec::with_capacity(box_others.len() + icon_others.len());
    all.extend_from_slice(box_others);
    all.extend_from_slice(icon_others);

    let (mut nx, mut ny, mut lines) = snap_box_and_guides(cur, &all, bounds, threshold);

    // 若吸附结果与某个现有自由图标发生严重重叠（中心距过近），取消导致重合的较弱轴吸附并回退到原坐标
    let overlaps_icon = |x: i32, y: i32| -> bool {
        let tx = (w * 3) / 5;
        let ty = (h * 3) / 5;
        icon_others
            .iter()
            .any(|o| (x - o.left).abs() < tx && (y - o.top).abs() < ty)
    };

    if overlaps_icon(nx, ny) {
        let raw_x = cur.left.clamp(bounds.left, (bounds.right - w).max(bounds.left));
        let raw_y = cur.top.clamp(bounds.top, (bounds.bottom - h).max(bounds.top));
        if !overlaps_icon(raw_x, ny) {
            nx = raw_x;
            lines.retain(|l| (l.x0 - l.x1).abs() > (l.y0 - l.y1).abs());
        } else if !overlaps_icon(nx, raw_y) {
            ny = raw_y;
            lines.retain(|l| (l.x0 - l.x1).abs() <= (l.y0 - l.y1).abs());
        } else {
            nx = raw_x;
            ny = raw_y;
            lines.clear();
        }
    }

    (nx, ny, lines)
}

/// 1D 活动边吸附通用助手（消除原先 `snap_resize_and_guides` 四次拷贝）
fn snap_edge_1d(
    cur: i32,
    allowed_min: i32,
    allowed_max: i32,
    bound_edge: i32,
    others: &[RECT],
    extract: impl Fn(&RECT) -> [i32; 2],
    threshold: i32,
) -> (i32, Option<i32>) {
    let mut best: Option<(i32, i32, bool)> = None;
    for o in others {
        for target in extract(o) {
            if target >= allowed_min && target <= allowed_max {
                let d = (target - cur).abs();
                if d <= threshold && best.map(|v| d < v.0).unwrap_or(true) {
                    best = Some((d, target, true));
                }
            }
        }
    }
    let d_edge = (bound_edge - cur).abs();
    if d_edge <= threshold
        && bound_edge >= allowed_min
        && bound_edge <= allowed_max
        && best.map(|v| d_edge < v.0).unwrap_or(true)
    {
        best = Some((d_edge, bound_edge, false));
    }
    match best {
        Some((_, target, from_box)) => (target, from_box.then_some(target)),
        None => (cur, None),
    }
}

/// 8 方向缩放时，对正在拖动的活动边进行桌面 0 空隙边界吸附 + 与其他格子边缘对齐辅助线
#[allow(clippy::too_many_arguments)]
pub fn snap_resize_and_guides(
    proposed: RECT,
    move_left: bool,
    move_right: bool,
    move_top: bool,
    move_bottom: bool,
    min_w: i32,
    min_h: i32,
    others: &[RECT],
    bounds: RECT,
    threshold: i32,
) -> (RECT, Vec<GuideLine>) {
    let mut l = proposed.left;
    let mut t = proposed.top;
    let mut r = proposed.right;
    let mut b = proposed.bottom;

    if move_left {
        l = l.clamp(bounds.left, (r - min_w).max(bounds.left));
    }
    if move_right {
        r = r.clamp((l + min_w).min(bounds.right), bounds.right);
    }
    if move_top {
        t = t.clamp(bounds.top, (b - min_h).max(bounds.top));
    }
    if move_bottom {
        b = b.clamp((t + min_h).min(bounds.bottom), bounds.bottom);
    }

    let snap_line_x = if move_left {
        let (nl, line) = snap_edge_1d(
            l,
            bounds.left,
            r - min_w,
            bounds.left,
            others,
            |o| [o.left, o.right],
            threshold,
        );
        l = nl;
        line
    } else if move_right {
        let (nr, line) = snap_edge_1d(
            r,
            l + min_w,
            bounds.right,
            bounds.right,
            others,
            |o| [o.left, o.right],
            threshold,
        );
        r = nr;
        line
    } else {
        None
    };

    let snap_line_y = if move_top {
        let (nt, line) = snap_edge_1d(
            t,
            bounds.top,
            b - min_h,
            bounds.top,
            others,
            |o| [o.top, o.bottom],
            threshold,
        );
        t = nt;
        line
    } else if move_bottom {
        let (nb, line) = snap_edge_1d(
            b,
            t + min_h,
            bounds.bottom,
            bounds.bottom,
            others,
            |o| [o.top, o.bottom],
            threshold,
        );
        b = nb;
        line
    } else {
        None
    };

    let mut lines = Vec::new();
    let pad = ((threshold as f32) * 1.1).clamp(12.0, 32.0);
    if let Some(line_x) = snap_line_x {
        let mut min_y = t;
        let mut max_y = b;
        for o in others {
            if o.left == line_x || o.right == line_x {
                min_y = min_y.min(o.top);
                max_y = max_y.max(o.bottom);
            }
        }
        lines.push(GuideLine {
            x0: line_x as f32,
            y0: (min_y as f32 - pad).max(bounds.top as f32),
            x1: line_x as f32,
            y1: (max_y as f32 + pad).min(bounds.bottom as f32),
        });
    }
    if let Some(line_y) = snap_line_y {
        let mut min_x = l;
        let mut max_x = r;
        for o in others {
            if o.top == line_y || o.bottom == line_y {
                min_x = min_x.min(o.left);
                max_x = max_x.max(o.right);
            }
        }
        lines.push(GuideLine {
            x0: (min_x as f32 - pad).max(bounds.left as f32),
            y0: line_y as f32,
            x1: (max_x as f32 + pad).min(bounds.right as f32),
            y1: line_y as f32,
        });
    }

    (
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        },
        lines,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn drag_snaps_flush_to_screen_edges_with_zero_gap() {
        let bounds = rect(0, 0, 3072, 1920);
        let (nx, ny, lines) = snap_box_and_guides(rect(2466, 1514, 3066, 1914), &[], bounds, 18);
        assert_eq!(nx, 3072 - 600);
        assert_eq!(ny, 1920 - 400);
        assert!(lines.is_empty());

        let (nx2, ny2, _) = snap_box_and_guides(rect(5, 5, 605, 405), &[], bounds, 18);
        assert_eq!(nx2, 0);
        assert_eq!(ny2, 0);
    }

    #[test]
    fn drag_flush_edge_with_aligned_sibling_shows_guide_line() {
        let bounds = rect(0, 0, 3072, 1920);
        let top_box = rect(2472, 0, 3072, 600);
        let (nx, ny, lines) = snap_box_and_guides(
            rect(2468, 700, 3068, 1100),
            &[top_box],
            bounds,
            18,
        );
        assert_eq!(nx, 2472);
        assert_eq!(ny, 700);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].x0, 2472.0);
    }

    #[test]
    fn resize_left_and_top_respects_min_size_and_anchors_opposite_edges() {
        let bounds = rect(0, 0, 3072, 1920);
        let (r, _) = snap_resize_and_guides(
            rect(950, 880, 1000, 900),
            true,
            false,
            true,
            false,
            420,
            220,
            &[],
            bounds,
            18,
        );
        assert_eq!(r.right, 1000);
        assert_eq!(r.bottom, 900);
        assert_eq!(r.left, 1000 - 420);
        assert_eq!(r.top, 900 - 220);
    }

    #[test]
    fn resize_snaps_flush_to_bounds_and_sibling_edges() {
        let bounds = rect(0, 0, 3072, 1920);
        let sibling = rect(2472, 0, 3072, 600);
        let (r_left, lines_left) = snap_resize_and_guides(
            rect(2466, 700, 3000, 1100),
            true,
            false,
            false,
            false,
            420,
            220,
            &[sibling],
            bounds,
            18,
        );
        assert_eq!(r_left.left, 2472);
        assert_eq!(r_left.right, 3000);
        assert_eq!(lines_left.len(), 1);

        let (r_right, lines_right) = snap_resize_and_guides(
            rect(2472, 700, 3064, 1915),
            false,
            true,
            false,
            true,
            420,
            220,
            &[sibling],
            bounds,
            18,
        );
        assert_eq!(r_right.right, 3072);
        assert_eq!(r_right.bottom, 1920);
        assert_eq!(lines_right.len(), 1);
    }

    #[test]
    fn free_icon_snap_avoids_overlapping_equal_size_sibling_icon() {
        let bounds = rect(0, 0, 1920, 1080);
        let existing_icon = rect(200, 300, 276, 386);
        // 拖动一个同尺寸自由图标靠近已有图标中心（仅偏 3px），不应 100% 重叠吸死到 (200, 300)
        let proposed = rect(203, 303, 279, 389);
        let (nx, ny, _) = snap_free_icon_and_guides(proposed, &[], &[existing_icon], bounds, 10);
        assert!(
            nx != existing_icon.left || ny != existing_icon.top,
            "自由图标吸附不得导致与同尺寸邻近自由图标 100% 重叠: ({nx}, {ny})"
        );
    }
}
