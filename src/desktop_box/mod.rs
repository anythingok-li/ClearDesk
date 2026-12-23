mod file_ops;
mod interaction;
mod menu;
mod model;
mod render;
mod wnd_proc;

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::DragAcceptFiles;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowRect, KillTimer, SetTimer, SetWindowPos, ShowWindow,
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WS_CLIPCHILDREN, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::app_msg::{TIMER_BOX_AUTOSCROLL, WM_APP_FOLDER_CHANGED};
use crate::config::{
    AppConfig, BoxMode, DesktopBoxConfig, ShortcutEntry, SortBy, ViewMode, MIN_BOX_WIDTH_DIP,
};
use crate::d2d::{GpuContext, WindowSurface};
use crate::guide::GuideLine;
use crate::icon::IconPool;
use crate::organizer::{list_unassigned_desktop_entries_opts, user_desktop_dir};
use crate::ui::window_drag::ResizeEdge;
use crate::util::{is_ignored_desktop_file_opts, normalize_path};
use crate::watcher::{folder_watcher_tag, FolderWatcher};
use crate::win32::{
    configure_transparent_window, get_window_dpi, place_window_at_z_anchor,
    place_window_in_desktop_layer_rect, primary_monitor_and_dock_bottom, scale_f32, scale_i32,
    sink_window_to_bottom, to_wide,
};
use crate::win32_raii::{register_window_class, OwnedHwnd};

pub use file_ops::{
    handle_drop_into_box_at, rename_disk_entry_inline, start_inline_rename_in_box, AsyncDropResult,
    AsyncPasteResult,
};
pub use model::{
    compute_marquee_rect, insert_manual_order_at, resolve_selected_index, resolve_selected_indices,
    BoxEntry, DropInsertSlot,
};
use model::sort_box_entries;
use wnd_proc::box_wnd_proc;

const BOX_CLASS_NAME: &str = "RustDeskOrganizerBoxClass";
pub const HEADER_HEIGHT_DIP: f32 = 36.0;
const RESIZE_EDGE_DIP: f32 = 6.0;
const RESIZE_TOP_EDGE_DIP: f32 = 5.0;
const RESIZE_CORNER_DIP: f32 = 12.0;

thread_local! {
    static ACTIVE_DRAG_SOURCE_BOX: RefCell<Option<String>> = const { RefCell::new(None) };
    static ACTIVE_DRAG_SOURCE_PAIRS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

struct ReorderBackup {
    anchor_target: String,
    moving_norms: HashSet<String>,
    prev_entries: Vec<BoxEntry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HeaderBtn {
    None,
    NewItem,
    ToggleView,
    Collapse,
    Menu,
}

#[derive(Clone, Copy, PartialEq)]
enum DragAction {
    None,
    ScrollbarDrag {
        start_y: f32,
        start_scroll: f32,
    },
    MoveWindow {
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_win_x: i32,
        start_win_y: i32,
    },
    ResizeWindow {
        edge: ResizeEdge,
        start_cursor_x: i32,
        start_cursor_y: i32,
        start_rect: RECT,
    },
    PendingItemDrag {
        entry_idx: usize,
        start_x: f32,
        start_y: f32,
    },
    ReorderItem {
        entry_idx: usize,
        cur_x: f32,
        cur_y: f32,
        moved: bool,
    },
    MarqueeSelect {
        start_x: f32,
        start_content_y: f32,
        cur_x: f32,
        cur_y: f32,
    },
    CrossDrag,
}

enum BoxMouseMoveOutcome {
    None,
    Guides(Vec<GuideLine>, f32),
    BackToSourceBox,
    CrossDragUpdate {
        cursor: POINT,
        dpi: f32,
        target: String,
        name: String,
    },
}

enum CrossDropTarget {
    None,
    Box {
        target_hwnd: HWND,
        items: Vec<(String, String)>,
        drop_pt: POINT,
    },
    Dock {
        paths: Vec<String>,
    },
    DesktopWallpaper {
        items: Vec<(Option<String>, String)>,
        drop_pt: POINT,
    },
}

pub enum BoxLeftDownAction {
    None,
    OpenMenu { anchor_pt: POINT },
    OpenNewItemMenu { target_dir: String, screen_pt: POINT },
}

pub enum BoxDblClickAction {
    None,
    OpenTarget(String),
    InlineRenameTitle {
        box_id: String,
        cur_title: String,
        screen_rect: RECT,
    },
}

pub struct DesktopBoxWindow {
    pub id: String,
    pub hwnd: HWND,
    pub coord_hwnd: HWND,
    surface: Option<WindowSurface>,
    win_w: u32,
    win_h: u32,
    title_fmt: IDWriteTextFormat,
    count_fmt: IDWriteTextFormat,
    grid_label_fmt: IDWriteTextFormat,
    list_name_fmt: IDWriteTextFormat,
    list_type_fmt: IDWriteTextFormat,
    cached_title_w: Option<(String, u32, f32)>,
    entries: Vec<BoxEntry>,
    item_rects: Vec<D2D_RECT_F>,
    title_hit_rect: D2D_RECT_F,
    dpi: f32,
    visible: bool,
    dirty_when_hidden: bool,
    scroll_y: f32,
    max_scroll: f32,
    scrollbar_hovered: bool,
    hovered_idx: Option<usize>,
    selected_targets: HashSet<String>,
    selection_anchor: Option<String>,
    primary_selected: Option<String>,
    marquee_base: HashSet<String>,
    pending_collapse_single: Option<String>,
    hovered_btn: HeaderBtn,
    mouse_in: bool,
    drag: DragAction,
    pending_drag_target: Option<String>,
    reorder_backup: Option<ReorderBackup>,
    cross_drag_items: Vec<(String, BoxEntry)>,
    drop_indicator: Option<DropInsertSlot>,
    watcher: Option<FolderWatcher>,
    watched_folder: Option<String>,
    watched_last_write: bool,
    watcher_tag: Option<usize>,
    last_drag_render: Instant,
    auto_scroll_active: bool,
    cross_drag_ext_since: Option<Instant>,
}

impl DesktopBoxWindow {
    pub fn register_class() {
        register_window_class(
            BOX_CLASS_NAME,
            Some(box_wnd_proc),
            CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            true,
        );
    }

    pub fn create(
        gpu: &GpuContext,
        coord_hwnd: HWND,
        box_cfg: &DesktopBoxConfig,
        app_cfg: &AppConfig,
        icons: &mut IconPool,
        visible: bool,
    ) -> Result<Self, String> {
        Self::register_class();
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide(BOX_CLASS_NAME);
            let title = to_wide(&box_cfg.title);

            let hwnd_guard = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN,
                    box_cfg.x,
                    box_cfg.y,
                    box_cfg.width.max(MIN_BOX_WIDTH_DIP),
                    box_cfg.height.max(110),
                    None,
                    None,
                    hinst,
                    None,
                )
                .map_err(|e| format!("创建桌面格子窗口失败: {:?}", e))?,
            );
            let hwnd = hwnd_guard.get();

            DragAcceptFiles(hwnd, true);
            configure_transparent_window(hwnd, true);

            let dpi = get_window_dpi(hwnd);
            let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
            let min_w = scale_i32(MIN_BOX_WIDTH_DIP, dpi);
            let min_h = scale_i32(110, dpi);
            let max_w = (rc_mon.right - rc_mon.left).max(min_w);
            let max_h = (safe_bottom - rc_mon.top).max(min_h);
            let px_w = scale_i32(box_cfg.width.max(MIN_BOX_WIDTH_DIP), dpi).clamp(min_w, max_w);
            let px_h = if box_cfg.collapsed {
                scale_i32(HEADER_HEIGHT_DIP as i32, dpi)
            } else {
                scale_i32(box_cfg.height.max(110), dpi).clamp(min_h, max_h)
            };
            let px_x = scale_i32(box_cfg.x, dpi)
                .clamp(rc_mon.left, (rc_mon.right - px_w).max(rc_mon.left));
            let px_y = scale_i32(box_cfg.y, dpi)
                .clamp(rc_mon.top, (safe_bottom - px_h).max(rc_mon.top));

            place_window_in_desktop_layer_rect(hwnd, px_x, px_y, px_w, px_h);

            let surface = if visible {
                Some(WindowSurface::new_swap_chain(
                    gpu,
                    hwnd,
                    px_w as u32,
                    px_h as u32,
                )?)
            } else {
                None
            };
            let title_fmt = gpu.create_text_format(scale_f32(13.0, dpi), true, false, true, false)?;
            let count_fmt =
                gpu.create_text_format(scale_f32(11.0, dpi), false, false, true, false)?;
            let grid_label_fmt =
                gpu.create_text_format(scale_f32(11.5, dpi), false, true, false, true)?;
            let list_name_fmt =
                gpu.create_text_format_aligned(scale_f32(12.0, dpi), false, 0, true, false)?;
            let list_type_fmt =
                gpu.create_text_format_aligned(scale_f32(10.0, dpi), false, 1, true, false)?;

            let mut bx = Self {
                id: box_cfg.id.clone(),
                hwnd: hwnd_guard.release(),
                coord_hwnd,
                surface,
                win_w: px_w.max(2) as u32,
                win_h: px_h.max(2) as u32,
                title_fmt,
                count_fmt,
                grid_label_fmt,
                list_name_fmt,
                list_type_fmt,
                cached_title_w: None,
                entries: Vec::new(),
                item_rects: Vec::new(),
                title_hit_rect: D2D_RECT_F::default(),
                dpi,
                visible,
                dirty_when_hidden: false,
                scroll_y: 0.0,
                max_scroll: 0.0,
                scrollbar_hovered: false,
                hovered_idx: None,
                selected_targets: HashSet::new(),
                selection_anchor: None,
                primary_selected: None,
                marquee_base: HashSet::new(),
                pending_collapse_single: None,
                hovered_btn: HeaderBtn::None,
                mouse_in: false,
                drag: DragAction::None,
                pending_drag_target: None,
                reorder_backup: None,
                cross_drag_items: Vec::new(),
                drop_indicator: None,
                watcher: None,
                watched_folder: None,
                watched_last_write: false,
                watcher_tag: None,
                last_drag_render: Instant::now() - Duration::from_secs(1),
                auto_scroll_active: false,
                cross_drag_ext_since: None,
            };

            bx.reload_entries(box_cfg, app_cfg);
            if visible {
                bx.render(gpu, icons, box_cfg);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            Ok(bx)
        }
    }

    pub(super) fn ensure_surface(&mut self, gpu: &GpuContext) {
        if self.surface.is_none() {
            if let Ok(s) = WindowSurface::new_swap_chain(gpu, self.hwnd, self.win_w, self.win_h) {
                self.surface = Some(s);
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(gpu, self.win_w, self.win_h);
        }
    }

    pub fn set_visible(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        box_cfg: &DesktopBoxConfig,
        app_cfg: &AppConfig,
        visible: bool,
    ) {
        if self.set_visible_batch(gpu, icons, box_cfg, app_cfg, visible) {
            gpu.commit_dcomp();
        }
    }

    /// 批量显隐格子：隐藏时延迟 DComp Commit，由调用方统一提交一次。
    pub fn set_visible_batch(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        box_cfg: &DesktopBoxConfig,
        app_cfg: &AppConfig,
        visible: bool,
    ) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        if visible {
            if self.dirty_when_hidden {
                self.dirty_when_hidden = false;
                self.reload_entries(box_cfg, app_cfg);
            }
            self.apply_geometry_from_config(gpu, box_cfg);
            self.render(gpu, icons, box_cfg);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            false
        } else {
            self.stop_auto_scroll_timer();
            self.hovered_idx = None;
            self.hovered_btn = HeaderBtn::None;
            self.scrollbar_hovered = false;
            self.mouse_in = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if let Some(surface) = self.surface.take() {
                surface.release_without_commit();
                true
            } else {
                false
            }
        }
    }

    pub fn flush_dirty_if_visible(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        box_cfg: &DesktopBoxConfig,
        app_cfg: &AppConfig,
    ) {
        if self.visible && self.dirty_when_hidden {
            self.dirty_when_hidden = false;
            self.reload_entries(box_cfg, app_cfg);
            self.render(gpu, icons, box_cfg);
        }
    }

    pub fn release_surface_for_gpu_reset(&mut self) {
        self.surface = None;
        self.cached_title_w = None;
    }

    pub fn recreate_after_gpu_reset(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) {
        self.cached_title_w = None;
        self.recreate_text_formats(gpu);
        if self.visible {
            self.ensure_surface(gpu);
            self.render(gpu, icons, cfg);
        }
    }

    fn recreate_text_formats(&mut self, gpu: &GpuContext) {
        if let Ok(f) = gpu.create_text_format(scale_f32(13.0, self.dpi), true, false, true, false) {
            self.title_fmt = f;
        }
        if let Ok(f) = gpu.create_text_format(scale_f32(11.0, self.dpi), false, false, true, false)
        {
            self.count_fmt = f;
        }
        if let Ok(f) = gpu.create_text_format(scale_f32(11.5, self.dpi), false, true, false, true) {
            self.grid_label_fmt = f;
        }
        if let Ok(f) =
            gpu.create_text_format_aligned(scale_f32(12.0, self.dpi), false, 0, true, false)
        {
            self.list_name_fmt = f;
        }
        if let Ok(f) =
            gpu.create_text_format_aligned(scale_f32(10.0, self.dpi), false, 1, true, false)
        {
            self.list_type_fmt = f;
        }
    }

    pub(super) fn start_auto_scroll_timer(&mut self) {
        if !self.auto_scroll_active {
            unsafe {
                SetTimer(self.hwnd, TIMER_BOX_AUTOSCROLL, 35, None);
            }
            self.auto_scroll_active = true;
        }
    }

    pub(super) fn stop_auto_scroll_timer(&mut self) {
        if self.auto_scroll_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_BOX_AUTOSCROLL);
            }
            self.auto_scroll_active = false;
        }
    }

    pub(super) fn should_render_drag_frame(&mut self) -> bool {
        let now = Instant::now();
        if now.saturating_duration_since(self.last_drag_render) >= Duration::from_millis(16) {
            self.last_drag_render = now;
            true
        } else {
            false
        }
    }

    pub fn inline_title_rename_rect(&self) -> Option<RECT> {
        let mut wr = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut wr).ok()?;
        }
        let min_w = scale_i32(140, self.dpi);
        let max_w = (self.win_w as i32 - scale_i32(96, self.dpi)).max(min_w);
        let title_w = (self.title_hit_rect.right - self.title_hit_rect.left).max(0.0) as i32;
        let edit_w = (title_w + scale_i32(44, self.dpi)).clamp(min_w, max_w);
        let edit_h = scale_i32(26, self.dpi);
        let base_left = if self.title_hit_rect.right > self.title_hit_rect.left {
            self.title_hit_rect.left.round() as i32
        } else {
            scale_i32(18, self.dpi)
        };
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let margin = scale_i32(6, self.dpi);
        let left = (wr.left + base_left)
            .clamp(rc_mon.left + margin, (rc_mon.right - edit_w - margin).max(rc_mon.left + margin));
        let top = (wr.top
            + ((scale_f32(HEADER_HEIGHT_DIP, self.dpi) - edit_h as f32) * 0.5).round() as i32)
            .clamp(rc_mon.top + margin, (safe_bottom - edit_h - margin).max(rc_mon.top + margin));
        Some(RECT {
            left,
            top,
            right: left + edit_w,
            bottom: top + edit_h,
        })
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn watcher_tag(&self) -> Option<usize> {
        self.watcher_tag
    }

    pub fn mark_dirty_when_hidden(&mut self) {
        self.dirty_when_hidden = true;
    }

    pub fn place_at_z_anchor(&mut self, insert_after: HWND) {
        if self.visible {
            place_window_at_z_anchor(self.hwnd, insert_after);
        }
    }

    pub fn sink_to_bottom(&mut self) {
        if self.visible {
            sink_window_to_bottom(self.hwnd);
        }
    }

    pub fn on_dpi_change(&mut self, gpu: &GpuContext, icons: &mut IconPool, cfg: &DesktopBoxConfig) {
        let old_dpi = self.dpi.max(1.0);
        self.dpi = get_window_dpi(self.hwnd);
        if (self.dpi - old_dpi).abs() > 0.5 && self.scroll_y > 0.0 {
            self.scroll_y *= self.dpi / old_dpi;
        }
        self.cached_title_w = None;
        self.recreate_text_formats(gpu);
        self.apply_geometry_from_config(gpu, cfg);
        self.render(gpu, icons, cfg);
    }

    pub fn apply_geometry_from_config(&mut self, gpu: &GpuContext, cfg: &DesktopBoxConfig) {
        let (rc_mon, safe_bottom) = primary_monitor_and_dock_bottom();
        let min_w = scale_i32(MIN_BOX_WIDTH_DIP, self.dpi);
        let min_h = scale_i32(110, self.dpi);
        let max_w = (rc_mon.right - rc_mon.left).max(min_w);
        let max_h = (safe_bottom - rc_mon.top).max(min_h);
        let px_w = scale_i32(cfg.width.max(MIN_BOX_WIDTH_DIP), self.dpi).clamp(min_w, max_w);
        let px_h = if cfg.collapsed {
            self.clear_selection_state();
            scale_i32(HEADER_HEIGHT_DIP as i32, self.dpi)
        } else {
            scale_i32(cfg.height.max(110), self.dpi).clamp(min_h, max_h)
        };
        let px_x = scale_i32(cfg.x, self.dpi)
            .clamp(rc_mon.left, (rc_mon.right - px_w).max(rc_mon.left));
        let px_y = scale_i32(cfg.y, self.dpi)
            .clamp(rc_mon.top, (safe_bottom - px_h).max(rc_mon.top));
        self.win_w = px_w.max(2) as u32;
        self.win_h = px_h.max(2) as u32;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_BOTTOM,
                px_x,
                px_y,
                px_w,
                px_h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        if self.visible {
            self.ensure_surface(gpu);
        }
    }

    pub fn reload_entries(&mut self, cfg: &DesktopBoxConfig, app_cfg: &AppConfig) {
        let mut list = Vec::new();
        match cfg.mode {
            BoxMode::DesktopGroup => {
                self.watcher = None;
                self.watched_folder = None;
                self.watched_last_write = false;
                self.watcher_tag = None;
                for it in &cfg.items {
                    let is_rb = crate::config::is_recycle_bin_target(&it.target);
                    if is_rb {
                        if !app_cfg.show_recycle_bin {
                            continue;
                        }
                    } else if !Path::new(&it.target).exists() {
                        continue;
                    }
                    list.push(BoxEntry::from_path_opts(
                        it.target.clone(),
                        is_rb.then(|| "回收站".to_string()),
                        cfg.show_extensions,
                    ));
                }
            }
            BoxMode::DesktopInbox => {
                self.watcher = None;
                self.watched_folder = None;
                self.watched_last_write = false;
                self.watcher_tag = None;
                for it in list_unassigned_desktop_entries_opts(app_cfg, cfg.show_dot_files) {
                    list.push(BoxEntry::from_path_opts(
                        it.target,
                        if cfg.show_extensions {
                            None
                        } else {
                            Some(it.name)
                        },
                        cfg.show_extensions,
                    ));
                }
            }
            BoxMode::Folder => {
                let target_folder = cfg.folder_path.clone();
                // 仅按修改时间或大小排序时监听 LAST_WRITE，避免下载/日志目录频繁写盘引起重载风暴
                let want_last_write =
                    matches!(cfg.sort_by, SortBy::ModifiedTime | SortBy::FileSize);
                if self.watched_folder != target_folder
                    || self.watched_last_write != want_last_write
                {
                    let tag = target_folder.as_deref().map(folder_watcher_tag);
                    self.watcher = target_folder.as_deref().zip(tag).and_then(|(f, t)| {
                        FolderWatcher::start(
                            f,
                            self.coord_hwnd,
                            WM_APP_FOLDER_CHANGED,
                            t,
                            want_last_write,
                        )
                    });
                    self.watched_folder = target_folder.clone();
                    self.watched_last_write = want_last_write;
                    self.watcher_tag = tag;
                }

                if let Some(folder) = target_folder {
                    if let Ok(rd) = fs::read_dir(&folder) {
                        for entry in rd.flatten() {
                            let fname = entry.file_name();
                            let fname_str = fname.to_string_lossy();
                            if is_ignored_desktop_file_opts(&fname_str, cfg.show_dot_files) {
                                continue;
                            }
                            let target = entry.path().to_string_lossy().to_string();
                            list.push(BoxEntry::from_path_opts(
                                target,
                                None,
                                cfg.show_extensions,
                            ));
                        }
                    }
                }
            }
            BoxMode::Shortcuts => {
                self.watcher = None;
                self.watched_folder = None;
                self.watched_last_write = false;
                self.watcher_tag = None;
                for it in &cfg.items {
                    let is_rb = crate::config::is_recycle_bin_target(&it.target);
                    if is_rb && !app_cfg.show_recycle_bin {
                        continue;
                    }
                    let name_ovr = if is_rb {
                        Some("回收站".to_string())
                    } else if cfg.show_extensions && Path::new(&it.target).exists() {
                        None
                    } else {
                        Some(it.name.clone())
                    };
                    list.push(BoxEntry::from_path_opts(
                        it.target.clone(),
                        name_ovr,
                        cfg.show_extensions,
                    ));
                }
            }
        }

        sort_box_entries(&mut list, cfg);
        self.entries = list;
        let existing_norms: HashSet<&str> = self
            .entries
            .iter()
            .map(|e| e.norm_target.as_str())
            .collect();
        self.selected_targets
            .retain(|norm| existing_norms.contains(norm.as_str()));
        if self
            .primary_selected
            .as_deref()
            .is_some_and(|p| !self.selected_targets.contains(p))
        {
            self.primary_selected = self
                .entries
                .iter()
                .find(|e| self.selected_targets.contains(&e.norm_target))
                .map(|e| e.norm_target.clone());
        }
        if self
            .selection_anchor
            .as_deref()
            .is_some_and(|a| !existing_norms.contains(a))
        {
            self.selection_anchor = self.primary_selected.clone();
        }
        match self.drag {
            DragAction::PendingItemDrag {
                start_x, start_y, ..
            } => {
                if let Some(new_idx) =
                    resolve_selected_index(&self.entries, &self.pending_drag_target)
                {
                    self.drag = DragAction::PendingItemDrag {
                        entry_idx: new_idx,
                        start_x,
                        start_y,
                    };
                } else {
                    self.drag = DragAction::None;
                    self.pending_drag_target = None;
                    self.pending_collapse_single = None;
                }
            }
            DragAction::ReorderItem {
                cur_x,
                cur_y,
                moved,
                ..
            } => {
                let drag_norm = self
                    .reorder_backup
                    .as_ref()
                    .map(|b| normalize_path(&b.anchor_target));
                if let Some(new_idx) = resolve_selected_index(&self.entries, &drag_norm) {
                    if let Some(bak) = self.reorder_backup.as_mut() {
                        bak.moving_norms
                            .retain(|norm| existing_norms.contains(norm.as_str()));
                    }
                    self.drag = DragAction::ReorderItem {
                        entry_idx: new_idx,
                        cur_x,
                        cur_y,
                        moved,
                    };
                } else {
                    self.drag = DragAction::None;
                    self.reorder_backup = None;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
            }
            _ => {}
        }
    }

    pub fn freeze_current_order_as_manual(&self, cfg: &mut DesktopBoxConfig) {
        cfg.sort_by = SortBy::Manual;
        match cfg.mode {
            BoxMode::DesktopGroup | BoxMode::Shortcuts => {
                cfg.items = self
                    .entries
                    .iter()
                    .map(|e| ShortcutEntry {
                        name: e.name.clone(),
                        target: e.target.clone(),
                    })
                    .collect();
            }
            BoxMode::Folder | BoxMode::DesktopInbox => {
                cfg.manual_order = self.entries.iter().map(|e| e.norm_target.clone()).collect();
            }
        }
    }

    pub fn target_dir_for_ops(cfg: &DesktopBoxConfig) -> Option<String> {
        match cfg.mode {
            BoxMode::Folder => cfg.folder_path.clone(),
            BoxMode::DesktopGroup | BoxMode::DesktopInbox => {
                user_desktop_dir().map(|p| p.to_string_lossy().to_string())
            }
            BoxMode::Shortcuts => None,
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        resolve_selected_index(&self.entries, &self.primary_selected)
            .or_else(|| resolve_selected_indices(&self.entries, &self.selected_targets).into_iter().next())
    }

    pub fn selected_indices(&self) -> Vec<usize> {
        resolve_selected_indices(&self.entries, &self.selected_targets)
    }

    pub fn has_selection(&self) -> bool {
        !self.selected_targets.is_empty()
    }

    pub fn is_target_selected(&self, norm: &str) -> bool {
        self.selected_targets.contains(norm)
    }

    pub fn is_dragging(&self) -> bool {
        self.drag != DragAction::None
    }

    pub fn set_single_selection(&mut self, norm: String) {
        self.selected_targets.clear();
        self.selected_targets.insert(norm.clone());
        self.selection_anchor = Some(norm.clone());
        self.primary_selected = Some(norm);
    }

    pub fn clear_selection_state(&mut self) -> bool {
        let had = !self.selected_targets.is_empty();
        self.selected_targets.clear();
        self.primary_selected = None;
        self.selection_anchor = None;
        self.pending_collapse_single = None;
        had
    }

    pub fn clear_selection(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) -> bool {
        if self.clear_selection_state() {
            self.render(gpu, icons, cfg);
            true
        } else {
            false
        }
    }

    pub fn select_all(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) -> bool {
        if cfg.collapsed || self.entries.is_empty() {
            return false;
        }
        self.selected_targets = self.entries.iter().map(|e| e.norm_target.clone()).collect();
        self.selection_anchor = self.entries.first().map(|e| e.norm_target.clone());
        self.primary_selected = self.entries.last().map(|e| e.norm_target.clone());
        self.render(gpu, icons, cfg);
        true
    }

    pub fn selected_entry(&self) -> Option<BoxEntry> {
        self.selected_index()
            .and_then(|i| self.entries.get(i).cloned())
    }

    pub fn selected_entries(&self) -> Vec<BoxEntry> {
        resolve_selected_indices(&self.entries, &self.selected_targets)
            .into_iter()
            .filter_map(|i| self.entries.get(i).cloned())
            .collect()
    }

    pub fn attach_extra_cross_drag_items(&mut self, extra: Vec<(String, BoxEntry)>) {
        let mut seen: HashSet<String> = self
            .cross_drag_items
            .iter()
            .map(|(sid, e)| format!("{}|{}", sid, e.norm_target))
            .collect();
        for (sid, e) in extra {
            let key = format!("{}|{}", sid, e.norm_target);
            if seen.insert(key) {
                self.cross_drag_items.push((sid, e));
            }
        }
    }

    pub fn is_cross_dragging(&self) -> bool {
        self.drag == DragAction::CrossDrag
    }

    pub fn set_drop_indicator(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
        slot: Option<DropInsertSlot>,
    ) {
        if self.drop_indicator != slot {
            self.drop_indicator = slot;
            self.render(gpu, icons, cfg);
        }
    }

    pub fn finish_cross_drag(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &DesktopBoxConfig,
    ) -> Vec<(String, String)> {
        if self.drag != DragAction::CrossDrag {
            return Vec::new();
        }
        self.drag = DragAction::None;
        self.cross_drag_ext_since = None;
        self.stop_auto_scroll_timer();
        let items: Vec<(String, String)> = self
            .cross_drag_items
            .drain(..)
            .map(|(sid, e)| (sid, e.target))
            .collect();
        if let Some(bak) = self.reorder_backup.take() {
            self.entries = bak.prev_entries;
        }
        unsafe {
            let _ = ReleaseCapture();
        }
        self.render(gpu, icons, cfg);
        items
    }

    pub fn hit_entry_at(&self, x: f32, y: f32, collapsed: bool) -> Option<(usize, BoxEntry)> {
        let idx = self.hit_item(x, y, collapsed)?;
        Some((idx, self.entries.get(idx)?.clone()))
    }

    pub fn prepare_inline_rename_rect(
        &mut self,
        gpu: &GpuContext,
        icons: &mut IconPool,
        cfg: &mut DesktopBoxConfig,
        target_norm: &str,
    ) -> Option<(BoxEntry, RECT, bool)> {
        let idx = self.entries.iter().position(|e| e.norm_target == target_norm)?;
        if cfg.collapsed {
            cfg.collapsed = false;
            self.apply_geometry_from_config(gpu, cfg);
        }
        self.set_single_selection(target_norm.to_string());

        let win_w = self.win_w as f32;
        let win_h = self.win_h as f32;
        let hh = scale_f32(HEADER_HEIGHT_DIP, self.dpi);
        let pad_x = scale_f32(10.0, self.dpi);
        let pad_y = scale_f32(8.0, self.dpi);
        let content_top = hh + scale_f32(2.0, self.dpi);
        let content_bottom = win_h - scale_f32(6.0, self.dpi);
        let content_h = (content_bottom - content_top).max(16.0);
        let inner_w = (win_w - pad_x * 2.0).max(40.0);

        match cfg.view_mode {
            ViewMode::Grid => {
                let icon_px = scale_f32(cfg.icon_size.clamp(28.0, 56.0), self.dpi);
                let cell_min_w = icon_px + scale_f32(36.0, self.dpi);
                let cols = ((inner_w / cell_min_w).floor() as usize).max(1);
                let cell_h = icon_px + scale_f32(45.0, self.dpi);
                let row_gap = scale_f32(6.0, self.dpi);
                let row = idx / cols;
                let item_top = pad_y + row as f32 * (cell_h + row_gap);
                let item_bottom = item_top + cell_h;
                if item_top < self.scroll_y {
                    self.scroll_y = item_top;
                } else if item_bottom > self.scroll_y + content_h {
                    self.scroll_y = item_bottom - content_h;
                }
            }
            ViewMode::List => {
                let row_h = scale_f32(30.0, self.dpi);
                let row_gap = scale_f32(3.0, self.dpi);
                let item_top = pad_y + idx as f32 * (row_h + row_gap);
                let item_bottom = item_top + row_h;
                if item_top < self.scroll_y {
                    self.scroll_y = item_top;
                } else if item_bottom > self.scroll_y + content_h {
                    self.scroll_y = item_bottom - content_h;
                }
            }
        }
        self.render(gpu, icons, cfg);

        let item_rect = *self.item_rects.get(idx)?;
        let entry = self.entries.get(idx)?.clone();
        let mut wr = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut wr).is_err() {
                return None;
            }
        }

        let (rect, center_align) = match cfg.view_mode {
            ViewMode::Grid => {
                let icon_px = scale_f32(cfg.icon_size.clamp(28.0, 56.0), self.dpi);
                let cell_w = item_rect.right - item_rect.left;
                let edit_w = (cell_w + scale_f32(28.0, self.dpi))
                    .max(scale_f32(138.0, self.dpi))
                    .round() as i32;
                let edit_h = scale_i32(28, self.dpi);
                let center_x = wr.left + ((item_rect.left + item_rect.right) * 0.5).round() as i32;
                let left = center_x - edit_w / 2;
                let top =
                    wr.top + (item_rect.top + icon_px + scale_f32(8.0, self.dpi)).round() as i32;
                (
                    RECT {
                        left,
                        top,
                        right: left + edit_w,
                        bottom: top + edit_h,
                    },
                    true,
                )
            }
            ViewMode::List => {
                let edit_h = scale_i32(26, self.dpi);
                let left = wr.left + (item_rect.left + scale_f32(32.0, self.dpi)).round() as i32;
                let right_pad = if cfg.show_type_badge { 58.0 } else { 8.0 };
                let right_raw =
                    wr.left + (item_rect.right - scale_f32(right_pad, self.dpi)).round() as i32;
                let right = right_raw.max(left + scale_i32(96, self.dpi));
                let top = wr.top
                    + (((item_rect.top + item_rect.bottom) * 0.5) - edit_h as f32 * 0.5).round()
                        as i32;
                (
                    RECT {
                        left,
                        top,
                        right,
                        bottom: top + edit_h,
                    },
                    false,
                )
            }
        };

        Some((entry, rect, center_align))
    }

    pub fn stop_watcher(&mut self) {
        self.stop_auto_scroll_timer();
        if let Some(mut w) = self.watcher.take() {
            w.stop();
        }
        self.watched_folder = None;
        self.watched_last_write = false;
        self.watcher_tag = None;
    }
}

impl Drop for DesktopBoxWindow {
    fn drop(&mut self) {
        self.stop_watcher();
        self.surface = None;
        unsafe {
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
