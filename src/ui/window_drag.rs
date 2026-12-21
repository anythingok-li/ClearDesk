use windows::core::PCWSTR;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    IDC_ARROW, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
};

/// 8 方向缩放边缘描述符（桌面格子与桌面时钟共享，消除逐字重复）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ResizeEdge {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl ResizeEdge {
    pub const NONE: Self = Self {
        left: false,
        right: false,
        top: false,
        bottom: false,
    };

    pub fn is_none(self) -> bool {
        !self.left && !self.right && !self.top && !self.bottom
    }

    pub fn cursor_id(self) -> PCWSTR {
        match (self.left, self.right, self.top, self.bottom) {
            (true, false, true, false) | (false, true, false, true) => IDC_SIZENWSE,
            (false, true, true, false) | (true, false, false, true) => IDC_SIZENESW,
            (true, false, false, false) | (false, true, false, false) => IDC_SIZEWE,
            (false, false, true, false) | (false, false, false, true) => IDC_SIZENS,
            _ => IDC_ARROW,
        }
    }
}

/// 统一 8 方向边角缩放命中计算
#[allow(clippy::too_many_arguments)]
pub fn hit_resize_edge(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    edge_h: f32,
    edge_t: f32,
    edge_b: f32,
    corner: f32,
    horizontal_only: bool,
    allow_br_diag: bool,
) -> ResizeEdge {
    if x < 0.0 || y < 0.0 || x > w || y > h {
        return ResizeEdge::NONE;
    }
    if horizontal_only {
        return ResizeEdge {
            left: x < edge_h,
            right: x >= w - edge_h,
            top: false,
            bottom: false,
        };
    }

    let on_l = x < edge_h;
    let on_r = x >= w - edge_h;
    let on_t = y < edge_t;
    let on_b = y >= h - edge_b;

    if allow_br_diag && x >= w - corner && y >= h - corner && (w - x) + (h - y) <= corner * 1.35 {
        return ResizeEdge {
            left: false,
            right: true,
            top: false,
            bottom: true,
        };
    }

    if !on_l && !on_r && !on_t && !on_b {
        return ResizeEdge::NONE;
    }

    let mut left = on_l || (x < corner && (on_t || on_b));
    let mut right = on_r || (x >= w - corner && (on_t || on_b));
    let mut top = on_t || (y < corner && (on_l || on_r));
    let mut bottom = on_b || (y >= h - corner && (on_l || on_r));

    if left && right {
        if x < w * 0.5 {
            right = false;
        } else {
            left = false;
        }
    }
    if top && bottom {
        if y < h * 0.5 {
            bottom = false;
        } else {
            top = false;
        }
    }

    ResizeEdge {
        left,
        right,
        top,
        bottom,
    }
}

/// 根据初始窗口矩形与光标偏移计算缩放后的候选矩形
pub fn compute_proposed_resize_rect(
    edge: ResizeEdge,
    start_rect: RECT,
    dx: i32,
    dy: i32,
) -> RECT {
    let mut proposed = start_rect;
    if edge.left {
        proposed.left += dx;
    }
    if edge.right {
        proposed.right += dx;
    }
    if edge.top {
        proposed.top += dy;
    }
    if edge.bottom {
        proposed.bottom += dy;
    }
    proposed
}
