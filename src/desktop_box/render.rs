use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use crate::config::{BoxMode, DesktopBoxConfig, SortBy, ViewMode};
use crate::d2d::{FrameCanvas, GpuContext, Rgba};
use crate::icon::IconPool;
use crate::win32::scale_f32;

use super::{DesktopBoxWindow, DragAction, HeaderBtn, HEADER_HEIGHT_DIP};

impl DesktopBoxWindow {
    fn draw_entry_text(
        &self,
        canvas: &FrameCanvas<'_>,
        text: &str,
        fmt: &windows::Win32::Graphics::DirectWrite::IDWriteTextFormat,
        rect: D2D_RECT_F,
        color: Rgba,
        low_opacity: bool,
    ) {
        if low_opacity {
            canvas.draw_text_ambient_shadow(text, fmt, rect, self.dpi, color);
        } else {
            canvas.draw_text_shadowed(text, fmt, rect, self.dpi, color);
        }
    }

    pub fn render(&mut self, gpu: &GpuContext, icons: &mut IconPool, cfg: &DesktopBoxConfig) {
        if !self.visible {
            return;
        }
        self.ensure_surface(gpu);
        let Some(surface) = self.surface.take() else {
            return;
        };

        let win_w = surface.width as f32;
        let win_h = surface.height as f32;
        let dpi = self.dpi;
        let hh = scale_f32(HEADER_HEIGHT_DIP, dpi);
        let stroke = scale_f32(1.3, dpi);
        let px1 = scale_f32(1.0, dpi);
        let accent_rgb = cfg.accent.rgb();
        let accent_rgba = |a: f32| Rgba::rgb(accent_rgb, a);
        let low_opacity = cfg.opacity <= 25;

        // 缓存标题宽度测量，避免每次悬停/滚动重复创建 IDWriteTextLayout
        let show_secondary = self.show_secondary_header_btns(win_w, cfg);
        let show_new_btn = show_secondary && Self::target_dir_for_ops(cfg).is_some();
        let btn_slots = if !show_secondary {
            2
        } else if show_new_btn {
            4
        } else {
            3
        };
        let right_reserved = scale_f32(12.0 + (btn_slots as f32) * 27.0, dpi);
        let count_text = if !cfg.show_item_count {
            String::new()
        } else if self.selected_targets.len() > 1 {
            format!("({}/{})", self.selected_targets.len(), self.entries.len())
        } else if cfg.collapsed || !self.entries.is_empty() {
            format!("({})", self.entries.len())
        } else {
            String::new()
        };
        let has_mode_badge = matches!(cfg.mode, BoxMode::Folder | BoxMode::DesktopInbox);
        let badge_w = if has_mode_badge {
            scale_f32(14.0, dpi)
        } else {
            0.0
        };
        let title_left = scale_f32(21.0, dpi) + badge_w;
        let header_avail_w = (win_w - right_reserved - title_left - scale_f32(8.0, dpi)).max(0.0);
        // 若开启数量角标，在标题空间充足时优先为其预留宽度，防止长标题将角标顶掉
        let count_reserve = if !count_text.is_empty() {
            let cw = gpu.measure_text_width(&count_text, &self.count_fmt, scale_f32(72.0, dpi));
            let need = cw + scale_f32(6.0, dpi);
            if header_avail_w > need + scale_f32(36.0, dpi) {
                need
            } else {
                0.0
            }
        } else {
            0.0
        };
        let max_title_w = (header_avail_w - count_reserve).max(0.0);

        let dpi_i = dpi.round() as i32;
        let measured_title_w = if cfg.title.trim().is_empty() {
            scale_f32(86.0, dpi).min(max_title_w)
        } else {
            match &self.cached_title_w {
                Some((t, d, w)) if t == &cfg.title && *d == dpi_i as u32 => (*w).min(max_title_w),
                _ => {
                    let w = gpu.measure_text_width(&cfg.title, &self.title_fmt, 4000.0);
                    self.cached_title_w = Some((cfg.title.clone(), dpi_i as u32, w));
                    w.min(max_title_w)
                }
            }
        };
        self.title_hit_rect = D2D_RECT_F {
            left: title_left - scale_f32(4.0, dpi),
            top: scale_f32(5.5, dpi),
            right: (title_left + measured_title_w + scale_f32(10.0, dpi))
                .min(title_left + max_title_w),
            bottom: hh - scale_f32(3.0, dpi),
        };

        // 循环外准备选中集合与拖拽集合，零重复归一化分配
        let selected_set = &self.selected_targets;
        let hovered_idx = self.hovered_idx;
        let hovered_btn = self.hovered_btn;
        let btn_base_alpha = if self.mouse_in || self.drop_indicator.is_some() {
            0.90
        } else {
            0.34
        };

        // 预先准备视口布局 & 视口内可见项懒加载图标
        self.item_rects.clear();
        let pad_x = scale_f32(10.0, dpi);
        let pad_y = scale_f32(8.0, dpi);
        let content_top = hh + scale_f32(2.0, dpi);
        let content_bottom = win_h - scale_f32(6.0, dpi);
        let content_h = (content_bottom - content_top).max(1.0);
        let inner_w = (win_w - pad_x * 2.0).max(40.0);

        let mut visible_icon_bmps: Vec<Option<windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>> =
            Vec::new();
        let mut visible_range: std::ops::Range<usize> = 0..0;
        let mut grid_params = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let mut list_params = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);

        if !cfg.collapsed {
            if self.entries.is_empty() {
                self.max_scroll = 0.0;
                self.scroll_y = 0.0;
            } else {
                match cfg.view_mode {
                    ViewMode::Grid => {
                        let icon_px = scale_f32(cfg.icon_size.clamp(28.0, 56.0), dpi);
                        let cell_min_w = icon_px + scale_f32(36.0, dpi);
                        let cols = ((inner_w / cell_min_w).floor() as usize).max(1);
                        let cell_w = inner_w / cols as f32;
                        let cell_h = icon_px + scale_f32(45.0, dpi);
                        let row_gap = scale_f32(6.0, dpi);
                        let rows = self.entries.len().div_ceil(cols);
                        let total_h = pad_y * 2.0
                            + rows as f32 * cell_h
                            + (rows.saturating_sub(1)) as f32 * row_gap;
                        self.max_scroll = (total_h - content_h).max(0.0);
                        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
                        grid_params = (icon_px, cell_w, cell_h, row_gap);

                        let step_y = (cell_h + row_gap).max(1.0);
                        let first_row =
                            ((self.scroll_y - pad_y).max(0.0) / step_y).floor() as usize;
                        let last_row = (((self.scroll_y + content_h - pad_y).max(0.0) / step_y)
                            .ceil() as usize
                            + 1)
                        .min(rows);
                        let vis_start = (first_row * cols).min(self.entries.len());
                        let vis_end = (last_row * cols).min(self.entries.len());
                        visible_range = vis_start..vis_end;

                        self.item_rects.reserve(self.entries.len());
                        visible_icon_bmps.resize(self.entries.len(), None);
                        let prefetch = cell_h;
                        for (i, entry) in self.entries.iter().enumerate() {
                            let col = i % cols;
                            let row = i / cols;
                            let x0 = pad_x + col as f32 * cell_w;
                            let y0 = content_top
                                + pad_y
                                + row as f32 * step_y
                                - self.scroll_y;
                            let r = D2D_RECT_F {
                                left: x0 + scale_f32(2.0, dpi),
                                top: y0,
                                right: x0 + cell_w - scale_f32(2.0, dpi),
                                bottom: y0 + cell_h,
                            };
                            self.item_rects.push(r);
                            // 仅懒加载视口内 + 上下 1 行预取范围内的图标纹理（带元数据 0 syscall 命中缓存）
                            if r.bottom >= content_top - prefetch
                                && r.top <= content_bottom + prefetch
                            {
                                visible_icon_bmps[i] = icons.get_for_path_with_meta(
                                    gpu,
                                    &entry.target,
                                    entry.is_dir,
                                    (entry.modified_ns / 1_000_000_000) as u64,
                                    entry.file_size,
                                );
                            }
                        }
                    }
                    ViewMode::List => {
                        let row_h = scale_f32(30.0, dpi);
                        let row_gap = scale_f32(3.0, dpi);
                        let icon_px = scale_f32(18.0, dpi);
                        let type_col_w = if cfg.show_type_badge {
                            scale_f32(54.0, dpi)
                        } else {
                            0.0
                        };
                        let total_h = pad_y * 2.0
                            + self.entries.len() as f32 * row_h
                            + (self.entries.len().saturating_sub(1)) as f32 * row_gap;
                        self.max_scroll = (total_h - content_h).max(0.0);
                        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
                        let sb_reserve = if self.max_scroll > 1.0 {
                            scale_f32(10.0, dpi)
                        } else {
                            0.0
                        };
                        let row_w = (inner_w - sb_reserve).max(60.0);
                        list_params = (row_h, row_gap, icon_px, type_col_w, row_w);

                        let step_y = (row_h + row_gap).max(1.0);
                        let vis_start = (((self.scroll_y - pad_y).max(0.0) / step_y).floor()
                            as usize)
                            .min(self.entries.len());
                        let vis_end = (((self.scroll_y + content_h - pad_y).max(0.0) / step_y)
                            .ceil() as usize
                            + 1)
                        .min(self.entries.len());
                        visible_range = vis_start..vis_end;

                        self.item_rects.reserve(self.entries.len());
                        visible_icon_bmps.resize(self.entries.len(), None);
                        let prefetch = row_h * 2.0;
                        for (i, entry) in self.entries.iter().enumerate() {
                            let y0 = content_top + pad_y + i as f32 * step_y - self.scroll_y;
                            let r = D2D_RECT_F {
                                left: pad_x,
                                top: y0,
                                right: pad_x + row_w,
                                bottom: y0 + row_h,
                            };
                            self.item_rects.push(r);
                            if r.bottom >= content_top - prefetch
                                && r.top <= content_bottom + prefetch
                            {
                                visible_icon_bmps[i] = icons.get_for_path_with_meta(
                                    gpu,
                                    &entry.target,
                                    entry.is_dir,
                                    (entry.modified_ns / 1_000_000_000) as u64,
                                    entry.file_size,
                                );
                            }
                        }
                    }
                }
            }
        }

        let cross_drag_norms: Vec<&str> = if self.drag == DragAction::CrossDrag {
            self.cross_drag_items
                .iter()
                .filter(|(sid, _)| sid == &self.id)
                .map(|(_, ce)| ce.norm_target.as_str())
                .collect()
        } else {
            Vec::new()
        };
        let reorder_drag = match self.drag {
            DragAction::ReorderItem {
                entry_idx,
                cur_x,
                cur_y,
                ..
            } => Some((entry_idx, cur_x, cur_y)),
            _ => None,
        };
        let reorder_moving_norms = if reorder_drag.is_some() {
            self.reorder_backup.as_ref().map(|b| &b.moving_norms)
        } else {
            None
        };
        let reorder_moving_count = reorder_moving_norms.map(|s| s.len()).unwrap_or(1).max(1);
        let marquee_rect = match self.drag {
            DragAction::MarqueeSelect {
                start_x,
                start_content_y,
                cur_x,
                cur_y,
            } => Some(super::compute_marquee_rect(
                start_x,
                start_content_y - self.scroll_y,
                cur_x,
                cur_y,
            )),
            _ => None,
        };
        let sb_thumb = if !cfg.collapsed && self.max_scroll > 1.0 {
            Some(self.scrollbar_thumb_rect(win_w, win_h))
        } else {
            None
        };

        let new_btn_r = self.new_item_btn_rect(win_w);
        let view_btn_r = self.view_btn_rect(win_w);
        let collapse_btn_r = self.collapse_btn_rect(win_w);
        let menu_btn_r = self.menu_btn_rect(win_w);

        surface.draw_frame(gpu, |canvas| {
            canvas.draw_glass_panel_opacity(win_w, win_h, dpi, cfg.opacity, true);

            if self.drop_indicator.is_some() {
                let glow_inset = scale_f32(1.0, dpi);
                let glow_rect = D2D_RECT_F {
                    left: glow_inset,
                    top: glow_inset,
                    right: win_w - glow_inset,
                    bottom: win_h - glow_inset,
                };
                canvas.fill_rounded_rect(glow_rect, scale_f32(12.0, dpi), accent_rgba(0.08));
                canvas.draw_rounded_rect(
                    glow_rect,
                    scale_f32(12.0, dpi),
                    scale_f32(1.6, dpi),
                    accent_rgba(0.82),
                );
            }

            let header_radius = scale_f32(12.0, dpi);
            if cfg.opacity > 0 {
                let header_clip = D2D_RECT_F {
                    left: px1,
                    top: px1,
                    right: win_w - px1,
                    bottom: hh,
                };
                canvas.push_clip(header_clip);
                canvas.fill_rounded_rect(
                    D2D_RECT_F {
                        left: px1,
                        top: px1,
                        right: win_w - px1,
                        bottom: if cfg.collapsed {
                            win_h - px1
                        } else {
                            hh + header_radius
                        },
                    },
                    header_radius,
                    Rgba::white(0.045),
                );
                canvas.pop_clip();
            }

            if !cfg.collapsed {
                canvas.draw_line(
                    px1,
                    hh,
                    win_w - px1,
                    hh,
                    px1,
                    Rgba::white(if cfg.opacity == 0 { 0.14 } else { 0.09 }),
                );
            }

            // 左侧主题色条
            let pill_w = scale_f32(3.2, dpi);
            let pill_h = scale_f32(14.0, dpi);
            let pill_x = scale_f32(11.0, dpi);
            let pill_y = (hh - pill_h) * 0.5;
            canvas.fill_rounded_rect(
                D2D_RECT_F {
                    left: pill_x,
                    top: pill_y,
                    right: pill_x + pill_w,
                    bottom: pill_y + pill_h,
                },
                pill_w * 0.5,
                accent_rgba(0.95),
            );

            // 极轻模式徽标（区分映射目录 / 桌面未分类）
            if has_mode_badge {
                let sz = scale_f32(10.5, dpi);
                let bx = scale_f32(19.0, dpi);
                let by = (hh - sz) * 0.5;
                let br = D2D_RECT_F {
                    left: bx,
                    top: by,
                    right: bx + sz,
                    bottom: by + sz,
                };
                let badge_c = Rgba::new(0.88, 0.92, 0.98, 0.62);
                match cfg.mode {
                    BoxMode::Folder => canvas.draw_mini_folder(br, scale_f32(1.0, dpi), badge_c),
                    BoxMode::DesktopInbox => {
                        canvas.draw_mini_inbox(br, scale_f32(1.0, dpi), badge_c)
                    }
                    _ => {}
                }
            }

            if !cfg.title.trim().is_empty() && max_title_w >= scale_f32(8.0, dpi) {
                self.draw_entry_text(
                    canvas,
                    &cfg.title,
                    &self.title_fmt,
                    D2D_RECT_F {
                        left: title_left,
                        top: 0.0,
                        right: title_left + max_title_w,
                        bottom: hh,
                    },
                    Rgba::new(0.96, 0.97, 1.0, 0.98),
                    low_opacity,
                );
            }

            // 低调数量角标（悬停或折叠时略清晰）
            if !count_text.is_empty() {
                let count_left = title_left + measured_title_w + scale_f32(5.0, dpi);
                let count_right = win_w - right_reserved - scale_f32(4.0, dpi);
                if count_right > count_left + scale_f32(14.0, dpi) {
                    let count_alpha = if cfg.collapsed || self.mouse_in {
                        0.66
                    } else {
                        0.40
                    };
                    self.draw_entry_text(
                        canvas,
                        &count_text,
                        &self.count_fmt,
                        D2D_RECT_F {
                            left: count_left,
                            top: 0.0,
                            right: count_right,
                            bottom: hh,
                        },
                        Rgba::new(0.86, 0.90, 0.96, count_alpha),
                        low_opacity,
                    );
                }
            }

            // 标题栏右侧按钮：平时柔淡降噪，悬停格子时提亮
            let btn_radius = scale_f32(6.0, dpi);
            if show_new_btn {
                let hov = hovered_btn == HeaderBtn::NewItem;
                if hov {
                    canvas.fill_rounded_rect(new_btn_r, btn_radius, accent_rgba(0.26));
                }
                canvas.draw_icon_plus(
                    new_btn_r,
                    stroke,
                    Rgba::new(0.96, 0.97, 1.0, if hov { 1.0 } else { btn_base_alpha }),
                );
            }

            if show_secondary {
                let hov = hovered_btn == HeaderBtn::ToggleView;
                if hov {
                    canvas.fill_rounded_rect(view_btn_r, btn_radius, Rgba::white(0.16));
                }
                let c = Rgba::new(0.95, 0.97, 1.0, if hov { 1.0 } else { btn_base_alpha * 0.96 });
                match cfg.view_mode {
                    ViewMode::Grid => canvas.draw_icon_list(view_btn_r, stroke, c),
                    ViewMode::List => canvas.draw_icon_grid(view_btn_r, stroke, c),
                }
            }

            {
                let hov = hovered_btn == HeaderBtn::Collapse;
                if hov {
                    canvas.fill_rounded_rect(collapse_btn_r, btn_radius, Rgba::white(0.16));
                }
                canvas.draw_icon_chevron(
                    collapse_btn_r,
                    cfg.collapsed,
                    stroke,
                    Rgba::new(0.95, 0.97, 1.0, if hov { 1.0 } else { btn_base_alpha * 0.96 }),
                );
            }

            {
                let hov = hovered_btn == HeaderBtn::Menu;
                if hov {
                    canvas.fill_rounded_rect(menu_btn_r, btn_radius, Rgba::white(0.16));
                }
                canvas.draw_icon_dots(
                    menu_btn_r,
                    stroke,
                    Rgba::new(0.95, 0.97, 1.0, if hov { 1.0 } else { btn_base_alpha * 0.96 }),
                );
            }

            if !cfg.collapsed {
                canvas.push_clip(D2D_RECT_F {
                    left: 0.0,
                    top: content_top,
                    right: win_w,
                    bottom: content_bottom,
                });

                if self.entries.is_empty() {
                    let hint = match cfg.mode {
                        BoxMode::DesktopInbox => "桌面新建的文件会实时出现在这里，可拖进任意格子",
                        BoxMode::DesktopGroup => "拖入桌面文件归类，或点右上角「+」新建文档/文件夹",
                        BoxMode::Folder => "拖入文件，或点右上角「+」新建文档/文件夹",
                        BoxMode::Shortcuts => "拖入程序或文件添加到此快捷格子",
                    };
                    self.draw_entry_text(
                        canvas,
                        hint,
                        &self.grid_label_fmt,
                        D2D_RECT_F {
                            left: pad_x,
                            top: content_top + content_h * 0.36,
                            right: win_w - pad_x,
                            bottom: content_bottom,
                        },
                        Rgba::new(0.86, 0.90, 0.96, 0.82),
                        low_opacity,
                    );
                } else if cfg.view_mode == ViewMode::Grid {
                    let (icon_px, cell_w, cell_h, _) = grid_params;
                    for i in visible_range.clone() {
                        let entry = &self.entries[i];
                        let cell_rect = self.item_rects[i];
                        if cell_rect.bottom < content_top || cell_rect.top > content_bottom {
                            continue;
                        }
                        if reorder_drag.is_some()
                            && reorder_moving_norms
                                .is_some_and(|s| s.contains(&entry.norm_target))
                        {
                            canvas.fill_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                accent_rgba(0.15),
                            );
                            canvas.draw_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                scale_f32(1.2, dpi),
                                accent_rgba(0.68),
                            );
                            continue;
                        }
                        let is_sel = selected_set.contains(&entry.norm_target);
                        let is_hov =
                            reorder_drag.is_none() && marquee_rect.is_none() && hovered_idx == Some(i);
                        let is_cross_src = cross_drag_norms.contains(&entry.norm_target.as_str());
                        if is_cross_src {
                            canvas.fill_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                accent_rgba(0.12),
                            );
                            canvas.draw_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                scale_f32(1.0, dpi),
                                accent_rgba(0.50),
                            );
                        } else if is_sel {
                            canvas.fill_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                accent_rgba(0.26),
                            );
                            canvas.draw_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                scale_f32(0.9, dpi),
                                accent_rgba(0.55),
                            );
                        } else if is_hov {
                            canvas.fill_rounded_rect(
                                cell_rect,
                                scale_f32(8.0, dpi),
                                Rgba::white(0.12),
                            );
                        }

                        let icon_left = (cell_rect.left + cell_rect.right - icon_px) * 0.5;
                        let icon_top = cell_rect.top + scale_f32(5.0, dpi);
                        let icon_rect = D2D_RECT_F {
                            left: icon_left,
                            top: icon_top,
                            right: icon_left + icon_px,
                            bottom: icon_top + icon_px,
                        };
                        if let Some(bmp) = visible_icon_bmps[i].as_ref() {
                            canvas.draw_bitmap(bmp, icon_rect, 1.0, false);
                        } else {
                            canvas.fill_rounded_rect(
                                icon_rect,
                                scale_f32(7.0, dpi),
                                Rgba::new(0.35, 0.55, 0.85, 0.85),
                            );
                        }

                        let text_rect = D2D_RECT_F {
                            left: cell_rect.left + scale_f32(3.0, dpi),
                            top: icon_rect.bottom + scale_f32(4.0, dpi),
                            right: cell_rect.right - scale_f32(3.0, dpi),
                            bottom: cell_rect.bottom - scale_f32(2.0, dpi),
                        };
                        self.draw_entry_text(
                            canvas,
                            &entry.name,
                            &self.grid_label_fmt,
                            text_rect,
                            Rgba::new(0.96, 0.97, 1.0, 0.97),
                            low_opacity,
                        );
                    }

                    // 拖拽浮起卡片（内缩在内容区内，防止直角边缘戳出 12dp 圆角框）
                    if let Some((di, cur_x, cur_y)) = reorder_drag {
                        if let Some(entry) = self.entries.get(di) {
                            let float_w = (cell_w - scale_f32(4.0, dpi))
                                .max(icon_px + scale_f32(24.0, dpi))
                                .min((win_w - pad_x).max(scale_f32(40.0, dpi)));
                            let margin_x = scale_f32(6.0, dpi);
                            let margin_y = scale_f32(3.0, dpi);
                            let left = (cur_x - float_w * 0.5)
                                .clamp(margin_x, (win_w - margin_x - float_w).max(margin_x));
                            let top = (cur_y - cell_h * 0.48).clamp(
                                content_top + margin_y,
                                (content_bottom - margin_y - cell_h).max(content_top + margin_y),
                            );
                            let float_rect = D2D_RECT_F {
                                left,
                                top,
                                right: left + float_w,
                                bottom: top + cell_h,
                            };
                            canvas.fill_rounded_rect(
                                float_rect,
                                scale_f32(9.0, dpi),
                                Rgba::new(0.16, 0.20, 0.28, 0.80),
                            );
                            canvas.draw_rounded_rect(
                                float_rect,
                                scale_f32(9.0, dpi),
                                scale_f32(1.1, dpi),
                                accent_rgba(0.82),
                            );
                            let float_icon = icon_px * 1.06;
                            let icon_left =
                                (float_rect.left + float_rect.right - float_icon) * 0.5;
                            let icon_top = float_rect.top + scale_f32(4.0, dpi);
                            let icon_rect = D2D_RECT_F {
                                left: icon_left,
                                top: icon_top,
                                right: icon_left + float_icon,
                                bottom: icon_top + float_icon,
                            };
                            if let Some(bmp) = visible_icon_bmps.get(di).and_then(|o| o.as_ref()) {
                                canvas.draw_bitmap(bmp, icon_rect, 0.95, true);
                            }
                            let text_rect = D2D_RECT_F {
                                left: float_rect.left + scale_f32(3.0, dpi),
                                top: icon_rect.bottom + scale_f32(3.0, dpi),
                                right: float_rect.right - scale_f32(3.0, dpi),
                                bottom: float_rect.bottom - scale_f32(2.0, dpi),
                            };
                            canvas.draw_text_shadowed(
                                &entry.name,
                                &self.grid_label_fmt,
                                text_rect,
                                dpi,
                                Rgba::new(0.98, 0.99, 1.0, 0.96),
                            );
                            if reorder_moving_count > 1 {
                                let badge_text = if reorder_moving_count > 99 {
                                    "99+".to_string()
                                } else {
                                    reorder_moving_count.to_string()
                                };
                                let bw = scale_f32(
                                    if reorder_moving_count > 99 {
                                        30.0
                                    } else if reorder_moving_count >= 10 {
                                        25.0
                                    } else {
                                        20.0
                                    },
                                    dpi,
                                );
                                let bh = scale_f32(17.0, dpi);
                                let brect = D2D_RECT_F {
                                    left: float_rect.right - bw - scale_f32(4.0, dpi),
                                    top: float_rect.top + scale_f32(4.0, dpi),
                                    right: float_rect.right - scale_f32(4.0, dpi),
                                    bottom: float_rect.top + scale_f32(4.0, dpi) + bh,
                                };
                                canvas.fill_rounded_rect(brect, bh * 0.5, accent_rgba(0.95));
                                canvas.draw_rounded_rect(
                                    brect,
                                    bh * 0.5,
                                    scale_f32(0.9, dpi),
                                    Rgba::white(0.85),
                                );
                                canvas.draw_text(
                                    &badge_text,
                                    &self.list_type_fmt,
                                    brect,
                                    Rgba::WHITE,
                                );
                            }
                        }
                    }

                    // 网格插入指示线（仅手动排序模式显示精确插槽；自动排序模式保留整格高亮光晕）
                    if cfg.sort_by == SortBy::Manual {
                        if let Some(slot) = self.drop_indicator {
                            if let Some(anchor) = slot.anchor_idx {
                                if let Some(r) = self.item_rects.get(anchor) {
                                    if r.bottom >= content_top && r.top <= content_bottom {
                                        let raw_x = if slot.after_anchor {
                                            r.right + scale_f32(2.0, dpi)
                                        } else {
                                            r.left - scale_f32(2.0, dpi)
                                        };
                                        let bar_x = raw_x
                                            .clamp(pad_x * 0.45, pad_x + inner_w + pad_x * 0.55);
                                        let bar_top = (r.top + scale_f32(5.0, dpi))
                                            .max(content_top + scale_f32(2.0, dpi));
                                        let bar_bottom = (r.bottom - scale_f32(5.0, dpi))
                                            .min(content_bottom - scale_f32(2.0, dpi));
                                        if bar_bottom > bar_top + scale_f32(4.0, dpi) {
                                            let halo_half = scale_f32(3.0, dpi);
                                            canvas.fill_rounded_rect(
                                                D2D_RECT_F {
                                                    left: bar_x - halo_half,
                                                    top: bar_top - scale_f32(2.0, dpi),
                                                    right: bar_x + halo_half,
                                                    bottom: bar_bottom + scale_f32(2.0, dpi),
                                                },
                                                halo_half,
                                                accent_rgba(0.34),
                                            );
                                            let line_half = scale_f32(1.4, dpi);
                                            canvas.fill_rounded_rect(
                                                D2D_RECT_F {
                                                    left: bar_x - line_half,
                                                    top: bar_top,
                                                    right: bar_x + line_half,
                                                    bottom: bar_bottom,
                                                },
                                                line_half,
                                                Rgba::new(
                                                    0.65_f32.max(accent_rgb.0),
                                                    0.88_f32.max(accent_rgb.1),
                                                    1.0,
                                                    0.98,
                                                ),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let (row_h, _, icon_px, type_col_w, row_w) = list_params;
                    for i in visible_range {
                        let entry = &self.entries[i];
                        let row_rect = self.item_rects[i];
                        if row_rect.bottom < content_top || row_rect.top > content_bottom {
                            continue;
                        }
                        if reorder_drag.is_some()
                            && reorder_moving_norms
                                .is_some_and(|s| s.contains(&entry.norm_target))
                        {
                            canvas.fill_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                accent_rgba(0.16),
                            );
                            canvas.draw_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                scale_f32(1.1, dpi),
                                accent_rgba(0.68),
                            );
                            continue;
                        }

                        let is_sel = selected_set.contains(&entry.norm_target);
                        let is_hov =
                            reorder_drag.is_none() && marquee_rect.is_none() && hovered_idx == Some(i);
                        let is_cross_src = cross_drag_norms.contains(&entry.norm_target.as_str());
                        if is_cross_src {
                            canvas.fill_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                accent_rgba(0.12),
                            );
                            canvas.draw_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                scale_f32(0.9, dpi),
                                accent_rgba(0.50),
                            );
                        } else if is_sel {
                            canvas.fill_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                accent_rgba(0.26),
                            );
                            canvas.draw_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                scale_f32(0.8, dpi),
                                accent_rgba(0.52),
                            );
                        } else if is_hov {
                            canvas.fill_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                Rgba::white(0.11),
                            );
                            // 悬停行左侧 2dp 主题色细条
                            let bar_w = scale_f32(2.0, dpi);
                            canvas.fill_rounded_rect(
                                D2D_RECT_F {
                                    left: row_rect.left + scale_f32(2.0, dpi),
                                    top: row_rect.top + scale_f32(6.0, dpi),
                                    right: row_rect.left + scale_f32(2.0, dpi) + bar_w,
                                    bottom: row_rect.bottom - scale_f32(6.0, dpi),
                                },
                                bar_w * 0.5,
                                accent_rgba(0.90),
                            );
                        } else if i % 2 == 1 {
                            canvas.fill_rounded_rect(
                                row_rect,
                                scale_f32(6.0, dpi),
                                Rgba::white(0.03),
                            );
                        }

                        let icon_left = row_rect.left + scale_f32(8.0, dpi);
                        let icon_top = row_rect.top + (row_h - icon_px) * 0.5;
                        let icon_rect = D2D_RECT_F {
                            left: icon_left,
                            top: icon_top,
                            right: icon_left + icon_px,
                            bottom: icon_top + icon_px,
                        };
                        if let Some(bmp) = visible_icon_bmps[i].as_ref() {
                            canvas.draw_bitmap(bmp, icon_rect, 1.0, false);
                        } else {
                            canvas.fill_rounded_rect(
                                icon_rect,
                                scale_f32(4.0, dpi),
                                Rgba::new(0.35, 0.55, 0.85, 0.85),
                            );
                        }

                        let name_left = icon_rect.right + scale_f32(8.0, dpi);
                        let min_name_w = scale_f32(20.0, dpi);
                        let show_badge = type_col_w > 1.0;
                        let name_right = if show_badge {
                            (row_rect.right - type_col_w - scale_f32(10.0, dpi))
                                .max(name_left + min_name_w)
                        } else {
                            (row_rect.right - scale_f32(8.0, dpi)).max(name_left + min_name_w)
                        };
                        self.draw_entry_text(
                            canvas,
                            &entry.name,
                            &self.list_name_fmt,
                            D2D_RECT_F {
                                left: name_left,
                                top: row_rect.top,
                                right: name_right,
                                bottom: row_rect.bottom,
                            },
                            Rgba::new(0.96, 0.97, 1.0, 0.97),
                            low_opacity,
                        );

                        // 仅当该格子显式开启「显示文件类型标签」时绘制右侧类型胶囊
                        if show_badge {
                            let pill_rect = D2D_RECT_F {
                                left: name_right + scale_f32(4.0, dpi),
                                top: row_rect.top + scale_f32(6.0, dpi),
                                right: row_rect.right - scale_f32(6.0, dpi),
                                bottom: row_rect.bottom - scale_f32(6.0, dpi),
                            };
                            canvas.fill_rounded_rect(
                                pill_rect,
                                scale_f32(4.0, dpi),
                                Rgba::white(0.06),
                            );
                            canvas.draw_text(
                                &entry.type_label,
                                &self.list_type_fmt,
                                pill_rect,
                                Rgba::new(0.82, 0.87, 0.95, 0.78),
                            );
                        }
                    }

                    // 列表拖拽浮起行
                    if let Some((di, _, cur_y)) = reorder_drag {
                        if let Some(entry) = self.entries.get(di) {
                            let top = (cur_y - row_h * 0.5).clamp(
                                content_top + scale_f32(2.0, dpi),
                                (content_bottom - scale_f32(2.0, dpi) - row_h)
                                    .max(content_top + scale_f32(2.0, dpi)),
                            );
                            let float_rect = D2D_RECT_F {
                                left: pad_x,
                                top,
                                right: pad_x + row_w,
                                bottom: top + row_h,
                            };
                            canvas.fill_rounded_rect(
                                float_rect,
                                scale_f32(7.0, dpi),
                                Rgba::new(0.16, 0.20, 0.28, 0.84),
                            );
                            canvas.draw_rounded_rect(
                                float_rect,
                                scale_f32(7.0, dpi),
                                scale_f32(1.1, dpi),
                                accent_rgba(0.82),
                            );
                            let icon_left = float_rect.left + scale_f32(8.0, dpi);
                            let icon_top = float_rect.top + (row_h - icon_px) * 0.5;
                            let icon_rect = D2D_RECT_F {
                                left: icon_left,
                                top: icon_top,
                                right: icon_left + icon_px,
                                bottom: icon_top + icon_px,
                            };
                            if let Some(bmp) = visible_icon_bmps.get(di).and_then(|o| o.as_ref()) {
                                canvas.draw_bitmap(bmp, icon_rect, 0.95, false);
                            }
                            let name_left = icon_rect.right + scale_f32(8.0, dpi);
                            let min_name_w = scale_f32(20.0, dpi);
                            let name_right = if type_col_w > 1.0 {
                                (float_rect.right - type_col_w - scale_f32(10.0, dpi))
                                    .max(name_left + min_name_w)
                            } else {
                                (float_rect.right - scale_f32(8.0, dpi)).max(name_left + min_name_w)
                            };
                            canvas.draw_text_shadowed(
                                &entry.name,
                                &self.list_name_fmt,
                                D2D_RECT_F {
                                    left: name_left,
                                    top: float_rect.top,
                                    right: name_right,
                                    bottom: float_rect.bottom,
                                },
                                dpi,
                                Rgba::new(0.98, 0.99, 1.0, 0.98),
                            );
                            if reorder_moving_count > 1 {
                                let badge_text = if reorder_moving_count > 99 {
                                    "×99+".to_string()
                                } else {
                                    format!("×{}", reorder_moving_count)
                                };
                                let bw = scale_f32(
                                    if reorder_moving_count > 99 {
                                        36.0
                                    } else if reorder_moving_count >= 10 {
                                        30.0
                                    } else {
                                        26.0
                                    },
                                    dpi,
                                );
                                let bh = scale_f32(18.0, dpi);
                                let brect = D2D_RECT_F {
                                    left: float_rect.right - bw - scale_f32(8.0, dpi),
                                    top: float_rect.top + (row_h - bh) * 0.5,
                                    right: float_rect.right - scale_f32(8.0, dpi),
                                    bottom: float_rect.top + (row_h + bh) * 0.5,
                                };
                                canvas.fill_rounded_rect(brect, bh * 0.5, accent_rgba(0.95));
                                canvas.draw_text(
                                    &badge_text,
                                    &self.list_type_fmt,
                                    brect,
                                    Rgba::WHITE,
                                );
                            }
                        }
                    }

                    // 列表插入指示线（仅手动排序模式显示精确插槽）
                    if cfg.sort_by == SortBy::Manual {
                        if let Some(slot) = self.drop_indicator {
                            if let Some(anchor) = slot.anchor_idx {
                                if let Some(r) = self.item_rects.get(anchor) {
                                    let bar_y = if slot.after_anchor {
                                        r.bottom + scale_f32(1.5, dpi)
                                    } else {
                                        r.top - scale_f32(1.5, dpi)
                                    };
                                    let margin = scale_f32(4.0, dpi);
                                    if bar_y >= content_top - margin
                                        && bar_y <= content_bottom + margin
                                    {
                                        let y_clamped = bar_y.clamp(
                                            content_top + scale_f32(2.0, dpi),
                                            content_bottom - scale_f32(2.0, dpi),
                                        );
                                        let left = pad_x + scale_f32(2.0, dpi);
                                        let right = (pad_x + row_w - scale_f32(2.0, dpi))
                                            .max(left + scale_f32(12.0, dpi));
                                        let halo_half = scale_f32(2.6, dpi);
                                        canvas.fill_rounded_rect(
                                            D2D_RECT_F {
                                                left,
                                                top: y_clamped - halo_half,
                                                right,
                                                bottom: y_clamped + halo_half,
                                            },
                                            halo_half,
                                            accent_rgba(0.34),
                                        );
                                        let line_half = scale_f32(1.25, dpi);
                                        canvas.fill_rounded_rect(
                                            D2D_RECT_F {
                                                left,
                                                top: y_clamped - line_half,
                                                right,
                                                bottom: y_clamped + line_half,
                                            },
                                            line_half,
                                            Rgba::new(
                                                0.65_f32.max(accent_rgb.0),
                                                0.88_f32.max(accent_rgb.1),
                                                1.0,
                                                0.98,
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                // 空白处橡皮筋框选矩形
                if let Some(mr) = marquee_rect {
                    if mr.right - mr.left > 2.0 || mr.bottom - mr.top > 2.0 {
                        let clamped = D2D_RECT_F {
                            left: mr.left.max(pad_x * 0.5),
                            top: mr.top.max(content_top),
                            right: mr.right.min(win_w - pad_x * 0.5),
                            bottom: mr.bottom.min(content_bottom),
                        };
                        if clamped.right > clamped.left && clamped.bottom > clamped.top {
                            canvas.fill_rounded_rect(
                                clamped,
                                scale_f32(3.0, dpi),
                                accent_rgba(0.18),
                            );
                            canvas.draw_rounded_rect(
                                clamped,
                                scale_f32(3.0, dpi),
                                scale_f32(1.0, dpi),
                                accent_rgba(0.78),
                            );
                        }
                    }
                }

                // 滚动条（平时纤细，悬停或拖拽加宽提亮）
                if let Some(sb_rect) = sb_thumb {
                    let active_sb = self.scrollbar_hovered
                        || matches!(self.drag, DragAction::ScrollbarDrag { .. });
                    let alpha = if active_sb { 0.58 } else { 0.32 };
                    canvas.fill_rounded_rect(
                        sb_rect,
                        (sb_rect.right - sb_rect.left) * 0.5,
                        Rgba::white(alpha),
                    );
                }

                canvas.pop_clip();

                // 右下角精致缩放纹理
                let s1 = scale_f32(4.0, dpi);
                let s2 = scale_f32(9.0, dpi);
                let s3 = scale_f32(13.0, dpi);
                canvas.draw_line(
                    win_w - s2,
                    win_h - s1,
                    win_w - s1,
                    win_h - s2,
                    px1,
                    Rgba::white(0.24),
                );
                canvas.draw_line(
                    win_w - s3,
                    win_h - s1,
                    win_w - s1,
                    win_h - s3,
                    px1,
                    Rgba::white(0.15),
                );
            }
        });

        self.surface = Some(surface);
    }
}
