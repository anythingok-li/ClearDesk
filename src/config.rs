use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::app_msg::WM_APP_CONFIG_SAVE_RESULT;
pub use crate::util::{display_name_from_path, normalize_path};

const MAX_CONFIG_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_BOXES_COUNT: usize = 64;
pub const MAX_FREE_ICONS_COUNT: usize = 256;
pub const MAX_DOCK_PINNED_COUNT: usize = 128;
pub const MAX_BOX_ITEMS_COUNT: usize = 4096;
pub const MIN_BOX_WIDTH_DIP: i32 = 150;
pub const RECYCLE_BIN_ICON_ID: &str = "sys-recycle-bin";
pub const RECYCLE_BIN_TARGET: &str = "shell:RecycleBinFolder";

pub fn is_recycle_bin_target(target: &str) -> bool {
    target.trim().eq_ignore_ascii_case(RECYCLE_BIN_TARGET)
}

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_SAVED_SIG: OnceLock<Mutex<HashMap<String, (u64, u64)>>> = OnceLock::new();

pub struct AsyncConfigSaveReport {
    pub seq: u64,
    pub result: Result<(), String>,
}

struct AsyncSaveState {
    pending: Option<(u64, PathBuf, AppConfig)>,
    stop: bool,
}

/// 独立单后台配置保存器：
/// 将 `serde_json` + `.bak` 校验 + 双 `sync_all()` + 瞬时锁重试 `sleep` 移出 UI 主线程，
/// 连续提交自动合并只写最新一份配置；退出/休眠时仍走同步落盘兜底。
pub struct AsyncConfigSaver {
    state: Arc<(Mutex<AsyncSaveState>, Condvar)>,
    next_seq: AtomicU64,
    join: Option<JoinHandle<()>>,
}

impl AsyncConfigSaver {
    pub fn start(coord_hwnd: HWND) -> Self {
        let state = Arc::new((
            Mutex::new(AsyncSaveState {
                pending: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let bg = state.clone();
        let hwnd_raw = coord_hwnd.0 as usize;
        let join = thread::spawn(move || {
            let (lock, cvar) = &*bg;
            loop {
                let task = {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    while guard.pending.is_none() && !guard.stop {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if let Some(item) = guard.pending.take() {
                        item
                    } else if guard.stop {
                        break;
                    } else {
                        continue;
                    }
                };
                let (seq, path, cfg) = task;
                let res = cfg.save_to_path(&path);
                if hwnd_raw != 0 {
                    let boxed = Box::new(AsyncConfigSaveReport { seq, result: res });
                    let raw = Box::into_raw(boxed) as usize;
                    unsafe {
                        if PostMessageW(
                            HWND(hwnd_raw as *mut c_void),
                            WM_APP_CONFIG_SAVE_RESULT,
                            WPARAM(raw),
                            LPARAM(0),
                        )
                        .is_err()
                        {
                            let _ = Box::from_raw(raw as *mut AsyncConfigSaveReport);
                        }
                    }
                }
            }
        });
        Self {
            state,
            next_seq: AtomicU64::new(1),
            join: Some(join),
        }
    }

    pub fn enqueue(&self, path: PathBuf, cfg: AppConfig) -> u64 {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let (lock, cvar) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.pending = Some((seq, path, cfg));
            cvar.notify_one();
        }
        seq
    }

    pub fn cancel_pending(&self) {
        let (lock, _) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.pending = None;
        }
    }

    pub fn stop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            cvar.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AsyncConfigSaver {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub dock: DockConfig,
    #[serde(default)]
    pub boxes: Vec<DesktopBoxConfig>,
    #[serde(default)]
    pub clock: ClockConfig,
    /// 拖到桌面空白壁纸处自由摆放的散落图标（文件真实路径 100% 保持原位不变）
    #[serde(default)]
    pub free_icons: Vec<FreeIconConfig>,
    /// 记录是否由 Rust Desk 主动隐藏了 Windows 原生桌面图标（用于退出或异常崩溃时安全恢复）
    #[serde(default)]
    pub hid_native_desktop_icons: bool,
    /// 是否在桌面上显示虚拟「回收站」自由图标
    #[serde(default = "default_true")]
    pub show_recycle_bin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreeIconConfig {
    pub id: String,
    pub target: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockFont {
    #[default]
    SegoeVariable,
    Bahnschrift,
    SitkaDisplay,
    CenturyGothic,
    CascadiaMono,
    SegoeScript,
}

impl ClockFont {
    pub const ALL: [ClockFont; 6] = [
        ClockFont::SegoeVariable,
        ClockFont::Bahnschrift,
        ClockFont::SitkaDisplay,
        ClockFont::CenturyGothic,
        ClockFont::CascadiaMono,
        ClockFont::SegoeScript,
    ];

    pub fn display_label(self) -> &'static str {
        match self {
            ClockFont::SegoeVariable => "Win11 极简细体（Segoe Variable）",
            ClockFont::Bahnschrift => "德标工业数字体（Bahnschrift）",
            ClockFont::SitkaDisplay => "杂志优雅衬线体（Sitka Display）",
            ClockFont::CenturyGothic => "极简几何圆弧体（Century Gothic）",
            ClockFont::CascadiaMono => "极客等宽数字体（Cascadia Mono）",
            ClockFont::SegoeScript => "文艺手写体（Segoe Script）",
        }
    }

    pub fn family_name(self) -> &'static str {
        match self {
            ClockFont::SegoeVariable => "Segoe UI Variable Display",
            ClockFont::Bahnschrift => "Bahnschrift",
            ClockFont::SitkaDisplay => "Sitka Display",
            ClockFont::CenturyGothic => "Century Gothic",
            ClockFont::CascadiaMono => "Cascadia Mono",
            ClockFont::SegoeScript => "Segoe Script",
        }
    }

    /// 不同字体字重微调，使大号壁纸时钟显得干净利落而不厚重
    pub fn weight(self) -> u32 {
        match self {
            ClockFont::SegoeVariable => 350, // SemiLight
            ClockFont::Bahnschrift => 350,   // SemiLight
            ClockFont::SitkaDisplay => 400,  // Normal
            ClockFont::CenturyGothic => 400, // Normal
            ClockFont::CascadiaMono => 350,  // SemiLight
            ClockFont::SegoeScript => 400,   // Normal
        }
    }

    /// 不同字体单字符宽高比系数，用于按窗口尺寸自适应铺满且不溢出
    pub fn width_factor(self) -> f32 {
        match self {
            ClockFont::SegoeVariable => 0.56,
            ClockFont::Bahnschrift => 0.54,
            ClockFont::SitkaDisplay => 0.56,
            ClockFont::CenturyGothic => 0.59,
            ClockFont::CascadiaMono => 0.63,
            ClockFont::SegoeScript => 0.72,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// None 表示自动水平居中于主屏幕正中间
    #[serde(default)]
    pub x: Option<i32>,
    /// 距离屏幕顶部的逻辑像素间距（默认 52dp，留出上方呼吸空间）
    #[serde(default = "default_clock_y")]
    pub y: i32,
    #[serde(default = "default_clock_width")]
    pub width: i32,
    #[serde(default = "default_clock_height")]
    pub height: i32,
    #[serde(default)]
    pub font: ClockFont,
    #[serde(default)]
    pub show_seconds: bool,
    #[serde(default = "default_true")]
    pub show_date: bool,
    /// true = 静默锁定位置与大小（鼠标经过无悬停阴影/光标变化，仅保留右键菜单）
    #[serde(default)]
    pub locked: bool,
}

fn default_clock_y() -> i32 {
    52
}

fn default_clock_width() -> i32 {
    360
}

fn default_clock_height() -> i32 {
    132
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            x: None,
            y: default_clock_y(),
            width: default_clock_width(),
            height: default_clock_height(),
            font: ClockFont::default(),
            show_seconds: false,
            show_date: true,
            locked: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockPositionMode {
    /// 默认：屏幕正下方，随自动隐藏任务栏弹出/收回上下移动
    #[default]
    FollowTaskbar,
    /// 固定在屏幕正下方（始终预留任务栏高度，不随任务栏弹跳也不被遮挡）
    FixedBottom,
    /// 自由拖动摆放并记忆自定义坐标
    Custom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockConfig {
    /// 距离底部任务栏（或屏幕底部）的逻辑像素间距
    #[serde(default = "default_bottom_gap")]
    pub bottom_gap: i32,
    /// 基础图标大小（逻辑像素）
    #[serde(default = "default_icon_size")]
    pub icon_size: f32,
    /// 悬停最大缩放倍率（紧致不裁切范围）
    #[serde(default = "default_hover_scale")]
    pub hover_scale: f32,
    /// 图标间距（逻辑像素）
    #[serde(default = "default_icon_spacing")]
    pub icon_spacing: f32,
    /// 是否显示正在运行中的窗口
    #[serde(default = "default_true")]
    pub show_running_apps: bool,
    /// Dock 背景透明度（0 = 完全透明仅留应用图标，1..100 = 玻璃底板浓度）
    #[serde(default = "default_dock_bg_opacity")]
    pub bg_opacity: u8,
    /// false = 智能层级（全屏/最大化不遮挡，鼠标移入或唤出任务栏浮到最上层）；true = 始终置顶
    #[serde(default)]
    pub always_on_top: bool,
    /// Dock 位置模式（默认屏幕正下方跟随任务栏）
    #[serde(default)]
    pub position_mode: DockPositionMode,
    /// 自定义位置左上角 X（逻辑像素，仅 position_mode == Custom 时生效）
    #[serde(default)]
    pub custom_x: Option<i32>,
    /// 自定义位置左上角 Y（逻辑像素，仅 position_mode == Custom 时生效）
    #[serde(default)]
    pub custom_y: Option<i32>,
    /// true = 锁定位置（默认，图标正常排序/上拖取消固定）；false = 解锁自由拖动整条 Dock
    #[serde(default = "default_true")]
    pub position_locked: bool,
    /// 固定在 Dock 上的应用或文件
    #[serde(default)]
    pub pinned: Vec<DockPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockPin {
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub args: String,
    /// 当 target 是 .lnk 快捷方式时，缓存其解析出的真实 exe 路径用于运行状态合并
    #[serde(default)]
    pub resolved_exe: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxMode {
    /// 桌面虚拟分组：文件真实路径 100% 保持在 Desktop 不变，仅按分类归属展示
    #[default]
    DesktopGroup,
    /// 桌面未分类实时区：自动捕获 Desktop 中未归入任何 DesktopGroup 的新建/未整理文件
    DesktopInbox,
    /// 独立文件夹映射模式：实时同步指定目录（如 D:\Work）
    Folder,
    /// 纯快捷方式清单模式：仅保存在配置 JSON 里，不移动磁盘文件
    Shortcuts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    /// 图标网格视图
    #[default]
    Grid,
    /// 紧凑小图标列表视图
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    Manual,
    #[default]
    Name,
    ModifiedTime,
    CreatedTime,
    FileType,
    FileSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxAccent {
    #[default]
    Blue,
    Amber,
    Emerald,
    Violet,
}

impl BoxAccent {
    pub fn rgb(self) -> (f32, f32, f32) {
        match self {
            BoxAccent::Blue => (0.35, 0.68, 1.0),
            BoxAccent::Amber => (0.96, 0.72, 0.30),
            BoxAccent::Emerald => (0.31, 0.82, 0.61),
            BoxAccent::Violet => (0.68, 0.56, 0.98),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShortcutEntry {
    pub name: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopBoxConfig {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub mode: BoxMode,
    #[serde(default)]
    pub view_mode: ViewMode,
    #[serde(default)]
    pub accent: BoxAccent,
    /// 当 mode == Folder 时对应的本地文件夹路径
    #[serde(default)]
    pub folder_path: Option<String>,
    /// 历史兼容字段（不再写入空数组）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_items: Vec<ShortcutEntry>,
    /// 当 mode == Shortcuts / DesktopGroup 时存放的入口
    #[serde(default)]
    pub items: Vec<ShortcutEntry>,
    /// 逻辑像素坐标与尺寸
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default = "default_box_icon_size")]
    pub icon_size: f32,
    /// 盒子背景透明度（0 = 极透无底，100 = 深邃不透）
    #[serde(default = "default_box_opacity")]
    pub opacity: u8,
    /// 每个格子独立的排序方式（默认按名称自然排序）
    #[serde(default)]
    pub sort_by: SortBy,
    /// 排序方向：true = 升序（A→Z / 从早到晚），false = 降序（Z→A / 最新在前）
    #[serde(default = "default_true")]
    pub sort_ascending: bool,
    /// 自动排序时是否将文件夹置顶显示（默认 true，统一所有自动排序模式行为）
    #[serde(default = "default_true")]
    pub folders_first: bool,
    /// Folder / DesktopInbox 等动态目录模式下持久化的自定义手动顺序（存归一化路径）
    #[serde(default)]
    pub manual_order: Vec<String>,
    /// 列表视图是否在右侧显示文件类型胶囊（应用 / 文件夹 / .pdf 等，默认 false 以全宽展示文件名并支持更窄格子）
    #[serde(default)]
    pub show_type_badge: bool,
    /// 标题栏是否显示格子内的项目数量角标（如 (3)，默认 false 保持标题栏极简清爽）
    #[serde(default)]
    pub show_item_count: bool,
    /// 是否显示普通文件的扩展名（如 .pdf / .docx，`.lnk`/`.url` 始终隐藏；默认 false 保持极简）
    #[serde(default)]
    pub show_extensions: bool,
    /// 是否显示 `.` 开头的隐藏文件（如 `.env` / `.gitignore`，默认 false 保持桌面清爽）
    #[serde(default)]
    pub show_dot_files: bool,
}

fn default_bottom_gap() -> i32 {
    12
}

fn default_icon_size() -> f32 {
    40.0
}

fn default_hover_scale() -> f32 {
    1.18
}

fn default_icon_spacing() -> f32 {
    8.0
}

fn default_box_icon_size() -> f32 {
    36.0
}

fn default_dock_bg_opacity() -> u8 {
    0
}

fn default_box_opacity() -> u8 {
    40
}

fn default_true() -> bool {
    true
}

impl Default for DockConfig {
    fn default() -> Self {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let pf86 = std::env::var("ProgramFiles(x86)")
            .unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());
        let pf = std::env::var("ProgramFiles")
            .unwrap_or_else(|_| r"C:\Program Files".to_string());

        let mut pinned = Vec::new();
        let candidates = [
            ("文件资源管理器", format!(r"{}\explorer.exe", windir)),
            (
                "Edge",
                format!(r"{}\Microsoft\Edge\Application\msedge.exe", pf86),
            ),
            (
                "Chrome",
                format!(r"{}\Google\Chrome\Application\chrome.exe", pf),
            ),
            ("记事本", format!(r"{}\System32\notepad.exe", windir)),
            ("终端", format!(r"{}\System32\cmd.exe", windir)),
        ];
        for (name, path) in candidates {
            if Path::new(&path).exists() {
                pinned.push(DockPin {
                    name: name.to_string(),
                    target: path.clone(),
                    args: String::new(),
                    resolved_exe: Some(path),
                });
            }
        }
        Self {
            bottom_gap: default_bottom_gap(),
            icon_size: default_icon_size(),
            hover_scale: default_hover_scale(),
            icon_spacing: default_icon_spacing(),
            show_running_apps: true,
            bg_opacity: default_dock_bg_opacity(),
            always_on_top: false,
            position_mode: DockPositionMode::FollowTaskbar,
            custom_x: None,
            custom_y: None,
            position_locked: true,
            pinned,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        let boxes_root = default_boxes_dir();
        let tools_dir = boxes_root.join("常用工具");
        let work_dir = boxes_root.join("工作区");
        let _ = fs::create_dir_all(&tools_dir);
        let _ = fs::create_dir_all(&work_dir);

        Self {
            dock: DockConfig::default(),
            boxes: vec![
                DesktopBoxConfig {
                    id: "box-tools".to_string(),
                    title: "常用工具".to_string(),
                    mode: BoxMode::Folder,
                    view_mode: ViewMode::Grid,
                    accent: BoxAccent::Blue,
                    folder_path: Some(tools_dir.to_string_lossy().to_string()),
                    extra_items: Vec::new(),
                    items: Vec::new(),
                    x: 28,
                    y: 28,
                    width: 320,
                    height: 250,
                    collapsed: false,
                    icon_size: default_box_icon_size(),
                    opacity: default_box_opacity(),
                    sort_by: SortBy::Name,
                    sort_ascending: true,
                    folders_first: true,
                    manual_order: Vec::new(),
                    show_type_badge: false,
                    show_item_count: false,
                    show_extensions: false,
                    show_dot_files: false,
                },
                DesktopBoxConfig {
                    id: "box-work".to_string(),
                    title: "工作区".to_string(),
                    mode: BoxMode::Folder,
                    view_mode: ViewMode::List,
                    accent: BoxAccent::Amber,
                    folder_path: Some(work_dir.to_string_lossy().to_string()),
                    extra_items: Vec::new(),
                    items: Vec::new(),
                    x: 28,
                    y: 296,
                    width: 320,
                    height: 250,
                    collapsed: false,
                    icon_size: default_box_icon_size(),
                    opacity: default_box_opacity(),
                    sort_by: SortBy::Name,
                    sort_ascending: true,
                    folders_first: true,
                    manual_order: Vec::new(),
                    show_type_badge: false,
                    show_item_count: false,
                    show_extensions: false,
                    show_dot_files: false,
                },
            ],
            clock: ClockConfig::default(),
            free_icons: Vec::new(),
            hid_native_desktop_icons: false,
            show_recycle_bin: true,
        }
    }
}

fn dir_has_any_app_data(dir: &Path) -> bool {
    dir.join("config.json").exists()
        || dir.join("config.json.bak").exists()
        || dir.join("layout_snapshot.json").exists()
}

fn resolve_config_dir(exe_dir: Option<&Path>, roaming_base: &Path) -> PathBuf {
    if let Some(dir) = exe_dir {
        if dir_has_any_app_data(dir) {
            return dir.to_path_buf();
        }
    }
    let new_dir = roaming_base.join("ClearDesk");
    if dir_has_any_app_data(&new_dir) {
        return new_dir;
    }
    let legacy_dir = roaming_base.join("rust-desk");
    if dir_has_any_app_data(&legacy_dir) {
        return legacy_dir;
    }
    new_dir
}

pub fn config_dir() -> PathBuf {
    static CACHED_DIR: OnceLock<PathBuf> = OnceLock::new();
    CACHED_DIR
        .get_or_init(|| {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf));
            let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
            resolve_config_dir(exe_dir.as_deref(), &base)
        })
        .clone()
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn layout_snapshot_path() -> PathBuf {
    config_dir().join("layout_snapshot.json")
}

fn sanitize_clock(clock: &mut ClockConfig) {
    clock.width = clock.width.clamp(160, 2400);
    clock.height = clock.height.clamp(64, 1200);
    clock.y = clock.y.clamp(-200, 4000);
    if let Some(ref mut x) = clock.x {
        *x = (*x).clamp(-2000, 8000);
    }
}

fn sanitize_box(b: &mut DesktopBoxConfig) {
    b.width = b.width.clamp(MIN_BOX_WIDTH_DIP, 4000);
    b.height = b.height.clamp(110, 3000);
    b.x = b.x.clamp(-2000, 8000);
    b.y = b.y.clamp(-2000, 4000);
    b.icon_size = if b.icon_size.is_finite() {
        b.icon_size.clamp(24.0, 64.0)
    } else {
        default_box_icon_size()
    };
    b.opacity = b.opacity.min(100);
    if b.items.len() > MAX_BOX_ITEMS_COUNT {
        b.items.truncate(MAX_BOX_ITEMS_COUNT);
    }
    if b.manual_order.len() > MAX_BOX_ITEMS_COUNT {
        b.manual_order.truncate(MAX_BOX_ITEMS_COUNT);
    }
}

fn sanitize_free_icons(list: &mut Vec<FreeIconConfig>) {
    if list.len() > MAX_FREE_ICONS_COUNT {
        list.truncate(MAX_FREE_ICONS_COUNT);
    }
    for fi in list.iter_mut() {
        fi.x = fi.x.clamp(-2000, 8000);
        fi.y = fi.y.clamp(-2000, 4000);
    }
}

fn read_text_capped(path: &Path) -> Result<String, std::io::Error> {
    let f = File::open(path)?;
    let meta = f.metadata()?;
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!("配置文件超过上限 {} MB", MAX_CONFIG_FILE_BYTES / 1024 / 1024),
        ));
    }
    let mut text = String::new();
    f.take(MAX_CONFIG_FILE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "配置文件内容超过大小上限",
        ));
    }
    Ok(text)
}

/// 记忆的桌面完整布局快照（独立存储在 layout_snapshot.json，不包含底部 Dock 固定应用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub saved_at: String,
    #[serde(default)]
    pub boxes: Vec<DesktopBoxConfig>,
    #[serde(default)]
    pub free_icons: Vec<FreeIconConfig>,
    #[serde(default)]
    pub clock: ClockConfig,
}

impl LayoutSnapshot {
    pub fn capture_from(cfg: &AppConfig, saved_at: String) -> Self {
        Self {
            saved_at,
            boxes: cfg.boxes.clone(),
            free_icons: cfg.free_icons.clone(),
            clock: cfg.clock.clone(),
        }
    }

    fn sanitize_checked(mut self) -> Result<Self, String> {
        if self.boxes.len() > MAX_BOXES_COUNT {
            return Err(format!(
                "记忆布局包含 {} 个格子（超过上限 {}），已保留原文件未截断",
                self.boxes.len(),
                MAX_BOXES_COUNT
            ));
        }
        if self.free_icons.len() > MAX_FREE_ICONS_COUNT {
            return Err(format!(
                "记忆布局包含 {} 个自由图标（超过上限 {}），已保留原文件未截断",
                self.free_icons.len(),
                MAX_FREE_ICONS_COUNT
            ));
        }
        for b in &self.boxes {
            if b.items.len() > MAX_BOX_ITEMS_COUNT || b.manual_order.len() > MAX_BOX_ITEMS_COUNT {
                return Err(format!(
                    "记忆布局中格子「{}」条目数超过上限 {}，已保留原文件未截断",
                    b.title, MAX_BOX_ITEMS_COUNT
                ));
            }
        }
        for b in &mut self.boxes {
            sanitize_box(b);
        }
        sanitize_free_icons(&mut self.free_icons);
        sanitize_clock(&mut self.clock);
        Ok(self)
    }

    /// 仅恢复桌面格子、桌面自由图标与时钟布局，严格保持底部 Dock 固定应用与设置不变
    pub fn apply_to(&self, cfg: &mut AppConfig) {
        cfg.boxes = self.boxes.clone();
        cfg.free_icons = self.free_icons.clone();
        cfg.clock = self.clock.clone();
    }

    pub fn save_default(&self) -> Result<(), String> {
        self.save_to_path(&layout_snapshot_path())
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        let checked = self.clone().sanitize_checked()?;
        let json = serde_json::to_string_pretty(&checked).map_err(|e| e.to_string())?;
        if json.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err(format!(
                "记忆布局文件大小超过上限 {} MB，已保留原快照未覆盖",
                MAX_CONFIG_FILE_BYTES / 1024 / 1024
            ));
        }
        write_file_atomic(path, json.as_bytes())
    }

    pub fn load_default() -> Result<Option<Self>, String> {
        Self::load_from_path(&layout_snapshot_path())
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        match read_text_capped(path) {
            Ok(text) => {
                let snap = serde_json::from_str::<LayoutSnapshot>(&text)
                    .map_err(|e| format!("记忆布局文件解析失败：{}", e))?;
                Ok(Some(snap.sanitize_checked()?))
            }
            Err(io_err) if io_err.kind() == ErrorKind::NotFound => Ok(None),
            Err(io_err) => Err(format!("读取记忆布局文件失败：{}", io_err)),
        }
    }
}

pub fn format_current_local_timestamp() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute
    )
}

pub fn default_boxes_dir() -> PathBuf {
    config_dir().join("boxes")
}

pub struct ConfigLoadReport {
    pub config: AppConfig,
    pub warning: Option<String>,
    /// 仅当主配置文件和有效备份均不存在、全新初始化默认配置时为 true（供首次冷启动自动整理与引导）
    pub created_fresh: bool,
}

fn backup_file_path(path: &Path) -> PathBuf {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    path.with_file_name(format!("{}.bak", fname))
}

fn next_corrupt_backup_path(path: &Path) -> PathBuf {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let first = path.with_file_name(format!("{}.corrupt.bak", fname));
    if !first.exists() {
        return first;
    }
    for i in 1..=999 {
        let p = path.with_file_name(format!("{}.corrupt.{}.bak", fname, i));
        if !p.exists() {
            return p;
        }
    }
    first
}

fn atomic_replace_local(src: &Path, dst: &Path) -> Result<(), String> {
    let w_src: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let w_dst: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(w_src.as_ptr()),
            PCWSTR(w_dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|e| format!("原子替换文件失败: {:?}", e))
    }
}

/// 排他临时文件 + fsync + 带瞬时锁重试的 MoveFileExW 原子替换（抵抗杀毒软件/云盘短暂占用）
fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let fname = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = target.with_file_name(format!("{}.tmp.{}.{}", fname, std::process::id(), seq));

    let write_res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    let mut last_err = String::new();
    for attempt in 0..5 {
        match atomic_replace_local(&tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e;
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err)
}

fn files_byte_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (File::open(a), File::open(b)) else {
        return false;
    };
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    loop {
        let Ok(na) = fa.read(&mut buf_a) else {
            return false;
        };
        let Ok(nb) = fb.read(&mut buf_b) else {
            return false;
        };
        if na != nb {
            return false;
        }
        if na == 0 {
            return true;
        }
        if buf_a[..na] != buf_b[..nb] {
            return false;
        }
    }
}

fn preserve_unreadable_original_if_needed(path: &Path) -> Result<Option<PathBuf>, String> {
    if !path.exists() {
        return Ok(None);
    }
    // 严格复用读取侧上限与反序列化检查：超大（>16 MiB）、非 UTF-8、语法损坏或读取失败都必须先留存原件
    let is_loadable = read_text_capped(path)
        .ok()
        .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok())
        .is_some();
    if is_loadable {
        return Ok(None);
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let first = path.with_file_name(format!("{}.corrupt.bak", fname));
    if first.exists() && files_byte_equal(path, &first) {
        return Ok(Some(first));
    }
    for i in 1..=999 {
        let p = path.with_file_name(format!("{}.corrupt.{}.bak", fname, i));
        if p.exists() && files_byte_equal(path, &p) {
            return Ok(Some(p));
        }
    }
    let dst = next_corrupt_backup_path(path);
    fs::copy(path, &dst)
        .map_err(|e| format!("原配置文件无法读取，且备份原始字节失败（已阻止覆盖）：{}", e))?;
    Ok(Some(dst))
}

impl AppConfig {
    pub fn sanitize_loaded(cfg: Self) -> Self {
        Self::sanitize_loaded_with_warnings(cfg).0
    }

    pub fn sanitize_loaded_with_warnings(mut cfg: Self) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        cfg.dock.bottom_gap = cfg.dock.bottom_gap.clamp(0, 400);
        cfg.dock.icon_size = if cfg.dock.icon_size.is_finite() {
            cfg.dock.icon_size.clamp(24.0, 72.0)
        } else {
            default_icon_size()
        };
        cfg.dock.icon_spacing = if cfg.dock.icon_spacing.is_finite() {
            cfg.dock.icon_spacing.clamp(2.0, 24.0)
        } else {
            default_icon_spacing()
        };
        // 允许 [1.0, 1.36] 完整缩放范围（1.0 = 关闭放大）
        cfg.dock.hover_scale = if !cfg.dock.hover_scale.is_finite() || cfg.dock.hover_scale > 1.36 {
            default_hover_scale()
        } else {
            cfg.dock.hover_scale.clamp(1.0, 1.36)
        };
        cfg.dock.bg_opacity = cfg.dock.bg_opacity.min(100);
        if let Some(ref mut cx) = cfg.dock.custom_x {
            *cx = (*cx).clamp(-2000, 8000);
        }
        if let Some(ref mut cy) = cfg.dock.custom_y {
            *cy = (*cy).clamp(-2000, 4000);
        }
        if cfg.dock.position_mode == DockPositionMode::Custom
            && (cfg.dock.custom_x.is_none() || cfg.dock.custom_y.is_none())
        {
            cfg.dock.position_mode = DockPositionMode::FollowTaskbar;
        }
        if cfg.dock.pinned.len() > MAX_DOCK_PINNED_COUNT {
            warnings.push(format!(
                "Dock 固定项共 {} 个，超过上限 {}，仅保留前 {} 个",
                cfg.dock.pinned.len(),
                MAX_DOCK_PINNED_COUNT,
                MAX_DOCK_PINNED_COUNT
            ));
            cfg.dock.pinned.truncate(MAX_DOCK_PINNED_COUNT);
        }

        if cfg.boxes.len() > MAX_BOXES_COUNT {
            warnings.push(format!(
                "桌面格子共 {} 个，超过上限 {}，仅保留前 {} 个",
                cfg.boxes.len(),
                MAX_BOXES_COUNT,
                MAX_BOXES_COUNT
            ));
            cfg.boxes.truncate(MAX_BOXES_COUNT);
        }
        for b in &mut cfg.boxes {
            if b.items.len() > MAX_BOX_ITEMS_COUNT {
                warnings.push(format!(
                    "格子「{}」条目共 {} 个，超过上限 {}，仅保留前 {} 个",
                    b.title,
                    b.items.len(),
                    MAX_BOX_ITEMS_COUNT,
                    MAX_BOX_ITEMS_COUNT
                ));
            }
            if b.manual_order.len() > MAX_BOX_ITEMS_COUNT {
                warnings.push(format!(
                    "格子「{}」手动顺序记录共 {} 条，超过上限 {}，仅保留前 {} 条",
                    b.title,
                    b.manual_order.len(),
                    MAX_BOX_ITEMS_COUNT,
                    MAX_BOX_ITEMS_COUNT
                ));
            }
            sanitize_box(b);
        }
        if cfg.free_icons.len() > MAX_FREE_ICONS_COUNT {
            warnings.push(format!(
                "桌面自由图标共 {} 个，超过上限 {}，仅保留前 {} 个",
                cfg.free_icons.len(),
                MAX_FREE_ICONS_COUNT,
                MAX_FREE_ICONS_COUNT
            ));
        }
        sanitize_free_icons(&mut cfg.free_icons);
        sanitize_clock(&mut cfg.clock);
        (cfg, warnings)
    }

    /// 统一去重添加 Dock 固定应用入口（消除 4 处分散实现与漏去重 Bug，并统一执行上限校验）
    pub fn pin_dock_item(
        &mut self,
        name: Option<String>,
        target: String,
        args: String,
        resolved_exe: Option<String>,
    ) -> bool {
        if self.dock.pinned.len() >= MAX_DOCK_PINNED_COUNT {
            return false;
        }
        let norm = normalize_path(&target);
        if self
            .dock
            .pinned
            .iter()
            .any(|p| normalize_path(&p.target) == norm)
        {
            return false;
        }
        let label = name.unwrap_or_else(|| display_name_from_path(&target));
        self.dock.pinned.push(DockPin {
            name: label,
            target,
            args,
            resolved_exe,
        });
        true
    }

    pub fn load_or_create_with_warning() -> ConfigLoadReport {
        Self::load_from_path(&config_path())
    }

    pub fn load_from_path(path: &Path) -> ConfigLoadReport {
        match read_text_capped(path) {
            Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
                Ok(cfg) => {
                    let (clean, warnings) = Self::sanitize_loaded_with_warnings(cfg);
                    let warning = if warnings.is_empty() {
                        None
                    } else {
                        let bak_dst = next_corrupt_backup_path(path);
                        let copied = fs::copy(path, &bak_dst).is_ok();
                        let mut msg = format!(
                            "配置中存在超出安全上限的数据，已按上限处理：\n• {}",
                            warnings.join("\n• ")
                        );
                        if copied {
                            msg.push_str(&format!("\n\n原超限配置已保留至：{}", bak_dst.display()));
                        }
                        Some(msg)
                    };
                    ConfigLoadReport {
                        config: clean,
                        warning,
                        created_fresh: false,
                    }
                }
                Err(parse_err) => {
                    // 绝不静默覆盖损坏配置：先完整留存损坏原件，再尝试从最近一次有效备份恢复
                    let corrupt_dst = next_corrupt_backup_path(path);
                    let backed_up = fs::copy(path, &corrupt_dst).is_ok();
                    let bak_path = backup_file_path(path);
                    if let Ok(bak_text) = read_text_capped(&bak_path) {
                        if let Ok(bak_cfg) = serde_json::from_str::<AppConfig>(&bak_text) {
                            let msg = if backed_up {
                                format!(
                                    "检测到配置文件解析失败（{}），已自动从最近有效备份恢复。\n损坏原件已保留至：{}",
                                    parse_err,
                                    corrupt_dst.display()
                                )
                            } else {
                                format!(
                                    "检测到配置文件解析失败（{}），已自动从最近有效备份恢复。",
                                    parse_err
                                )
                            };
                            return ConfigLoadReport {
                                config: Self::sanitize_loaded(bak_cfg),
                                warning: Some(msg),
                                created_fresh: false,
                            };
                        }
                    }

                    let msg = if backed_up {
                        format!(
                            "配置文件解析失败（{}），已将原文件备份至：\n{}\n\n程序本次使用默认配置运行，未覆盖你的原备份文件。",
                            parse_err,
                            corrupt_dst.display()
                        )
                    } else {
                        format!(
                            "配置文件解析失败（{}），本次使用默认配置运行，请检查：{}",
                            parse_err,
                            path.display()
                        )
                    };
                    ConfigLoadReport {
                        config: Self::default(),
                        warning: Some(msg),
                        created_fresh: false,
                    }
                }
            },
            Err(io_err) if io_err.kind() == ErrorKind::NotFound => {
                let bak_path = backup_file_path(path);
                if let Ok(bak_text) = read_text_capped(&bak_path) {
                    if let Ok(bak_cfg) = serde_json::from_str::<AppConfig>(&bak_text) {
                        let clean = Self::sanitize_loaded(bak_cfg);
                        let _ = clean.save_to_path(path);
                        return ConfigLoadReport {
                            config: clean,
                            warning: Some(format!(
                                "未找到主配置文件，已自动从最近有效备份恢复：{}",
                                bak_path.display()
                            )),
                            created_fresh: false,
                        };
                    }
                }
                let cfg = Self::default();
                let _ = cfg.save_to_path(path);
                ConfigLoadReport {
                    config: cfg,
                    warning: None,
                    created_fresh: true,
                }
            }
            Err(io_err) => {
                // 文件存在但暂时无法读取（含非 UTF-8 字节、被占用、超限或权限受限）：先保留原始字节副本再尝试备份恢复
                let preserved = preserve_unreadable_original_if_needed(path).ok().flatten();
                let bak_path = backup_file_path(path);
                if let Ok(bak_text) = read_text_capped(&bak_path) {
                    if let Ok(bak_cfg) = serde_json::from_str::<AppConfig>(&bak_text) {
                        let mut msg = format!(
                            "读取配置文件失败（{}），已临时从最近有效备份加载。",
                            io_err
                        );
                        if let Some(p) = preserved {
                            msg.push_str(&format!("\n原文件原始字节已保留至：{}", p.display()));
                        }
                        return ConfigLoadReport {
                            config: Self::sanitize_loaded(bak_cfg),
                            warning: Some(msg),
                            created_fresh: false,
                        };
                    }
                }
                let mut msg = format!(
                    "读取配置文件失败（{}），已保留原文件未覆盖，本次暂用默认配置运行。",
                    io_err
                );
                if let Some(p) = preserved {
                    msg.push_str(&format!("\n原文件原始字节已保留至：{}", p.display()));
                }
                ConfigLoadReport {
                    config: Self::default(),
                    warning: Some(msg),
                    created_fresh: false,
                }
            }
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to_path(&config_path())
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        if json.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err(format!(
                "配置序列化体积超过上限 {} MB，已阻止写入",
                MAX_CONFIG_FILE_BYTES / 1024 / 1024
            ));
        }

        // 内容哈希去重短路：若上次已成功写入相同字节且磁盘文件长度未变，跳过双 fsync 减轻 SSD 磨损与卡顿
        let mut hasher = DefaultHasher::new();
        json.as_bytes().hash(&mut hasher);
        let content_hash = hasher.finish();
        let path_key = normalize_path(&path.to_string_lossy());
        let expected_len = json.len() as u64;
        if let Ok(cache) = LAST_SAVED_SIG.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            if cache.get(&path_key) == Some(&(content_hash, expected_len))
                && fs::metadata(path).map(|m| m.len() == expected_len).unwrap_or(false)
            {
                return Ok(());
            }
        }

        // 仅当现有 config.json 本身在体积上限内且可合法反序列化时，才刷新最近有效备份 .bak；
        // 若原文件超大（>16 MiB）、含非法 UTF-8 或 JSON 损坏，必须先流式备份原始字节，备份失败则拒绝覆盖原件
        if path.exists() {
            if let Ok(existing_text) = read_text_capped(path) {
                if serde_json::from_str::<AppConfig>(&existing_text).is_ok() {
                    let bak = backup_file_path(path);
                    let _ = write_file_atomic(&bak, existing_text.as_bytes());
                } else {
                    let _ = preserve_unreadable_original_if_needed(path)?;
                }
            } else {
                let _ = preserve_unreadable_original_if_needed(path)?;
            }
        }
        write_file_atomic(path, json.as_bytes())?;
        if let Ok(mut cache) = LAST_SAVED_SIG.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            if cache.len() >= 16 {
                cache.clear();
            }
            cache.insert(path_key, (content_hash, expected_len));
        }
        Ok(())
    }

    pub fn next_box_id(&self) -> String {
        let mut idx = self.boxes.len() + 1;
        loop {
            let candidate = format!("box-{}", idx);
            if !self.boxes.iter().any(|b| b.id == candidate) {
                return candidate;
            }
            idx += 1;
        }
    }

    pub fn next_free_icon_id(&self) -> String {
        let mut idx = self.free_icons.len() + 1;
        loop {
            let candidate = format!("free-{}", idx);
            if !self.free_icons.iter().any(|f| f.id == candidate) {
                return candidate;
            }
            idx += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_config_is_preserved_not_overwritten_and_recovers_from_bak() {
        let dir = std::env::temp_dir().join(format!("rust_desk_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        // 1. 先保存两版合法配置，确保 .bak 自动留存最近有效配置
        let mut valid_v1 = AppConfig::default();
        valid_v1.boxes.clear();
        valid_v1.clock.y = 77;
        valid_v1.save_to_path(&cfg_file).unwrap();

        let mut valid_v2 = valid_v1.clone();
        valid_v2.clock.y = 88;
        valid_v2.save_to_path(&cfg_file).unwrap();
        assert!(backup_file_path(&cfg_file).exists());

        // 2. 写入损坏 JSON：加载绝不能覆盖原文件，应留存 corrupt 备份并从 .bak 恢复 v1（clock.y=77）
        let corrupt_payload = "{ \"clock\": { \"y\": \"broken\" } ";
        fs::write(&cfg_file, corrupt_payload).unwrap();

        let report = AppConfig::load_from_path(&cfg_file);
        assert!(report.warning.is_some());
        assert_eq!(report.config.clock.y, 77);
        assert_eq!(fs::read_to_string(&cfg_file).unwrap(), corrupt_payload);
        assert!(dir.join("config.json.corrupt.bak").exists());

        // 3. 若没有 .bak 时遇到损坏 JSON：同样绝不静默覆盖原损坏文件
        let _ = fs::remove_file(backup_file_path(&cfg_file));
        let report2 = AppConfig::load_from_path(&cfg_file);
        assert!(report2.warning.is_some());
        assert_eq!(fs::read_to_string(&cfg_file).unwrap(), corrupt_payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_loaded_clamps_extreme_values_and_deduplicates_dock_pins() {
        let mut cfg = AppConfig::default();
        cfg.dock.bottom_gap = i32::MAX;
        cfg.dock.hover_scale = 5.0;
        cfg.dock.bg_opacity = 250;
        cfg.dock.icon_size = f32::NAN;
        cfg.clock.width = 99999;
        cfg.clock.height = 10;
        cfg.boxes[0].opacity = 200;
        cfg.boxes[0].width = 10;

        let clean = AppConfig::sanitize_loaded(cfg);
        assert_eq!(clean.dock.bottom_gap, 400);
        assert_eq!(clean.dock.hover_scale, default_hover_scale());
        assert_eq!(clean.dock.bg_opacity, 100);
        assert_eq!(clean.dock.icon_size, default_icon_size());
        assert_eq!(clean.clock.width, 2400);
        assert_eq!(clean.clock.height, 64);
        assert_eq!(clean.boxes[0].opacity, 100);
        assert_eq!(clean.boxes[0].width, MIN_BOX_WIDTH_DIP);
        assert!(!clean.boxes[0].show_type_badge);
        assert!(!clean.boxes[0].show_item_count);

        let mut cfg2 = AppConfig::default();
        cfg2.dock.pinned.clear();
        assert!(cfg2.pin_dock_item(None, r"C:\Apps\Demo.exe".to_string(), String::new(), None));
        assert!(!cfg2.pin_dock_item(None, r"c:/apps/demo.exe".to_string(), String::new(), None));
        assert_eq!(cfg2.dock.pinned.len(), 1);
    }

    #[test]
    fn dock_position_fields_are_backward_compatible_and_sanitized() {
        let legacy_json = r#"{ "dock": { "bottom_gap": 12, "icon_size": 44.0 }, "boxes": [{ "id": "b1", "title": "旧格", "x": 10, "y": 10, "width": 160, "height": 200 }] }"#;
        let parsed: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.dock.position_mode, DockPositionMode::FollowTaskbar);
        assert!(parsed.dock.position_locked);
        assert_eq!(parsed.dock.custom_x, None);
        assert_eq!(parsed.dock.custom_y, None);
        assert!(!parsed.boxes[0].show_type_badge);
        assert!(!parsed.boxes[0].show_item_count);
        assert_eq!(AppConfig::sanitize_loaded(parsed.clone()).boxes[0].width, 160);

        let mut custom_missing = parsed.clone();
        custom_missing.dock.position_mode = DockPositionMode::Custom;
        custom_missing.dock.custom_x = Some(99999);
        custom_missing.dock.custom_y = None;
        let clean = AppConfig::sanitize_loaded(custom_missing);
        assert_eq!(clean.dock.position_mode, DockPositionMode::FollowTaskbar);
        assert_eq!(clean.dock.custom_x, Some(8000));
        assert_eq!(clean.dock.custom_y, None);
    }

    #[test]
    fn non_utf8_config_original_bytes_are_preserved_across_load_and_save() {
        let dir = std::env::temp_dir().join(format!("rust_desk_utf8_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");
        let raw_bytes = vec![0xFFu8, 0xFE, 0x80, 0x7B, 0x7D];
        fs::write(&cfg_file, &raw_bytes).unwrap();

        let report = AppConfig::load_from_path(&cfg_file);
        assert!(report.warning.is_some());
        let bak_file = dir.join("config.json.corrupt.bak");
        assert!(bak_file.exists());
        assert_eq!(fs::read(&bak_file).unwrap(), raw_bytes);

        // 即使随后执行 save_to_path，原非 UTF-8 字节备份仍完好无损
        report.config.save_to_path(&cfg_file).unwrap();
        assert_eq!(fs::read(&bak_file).unwrap(), raw_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_config_warns_and_pin_dock_item_enforces_limit() {
        let mut cfg = AppConfig::default();
        cfg.dock.pinned.clear();
        for i in 0..MAX_DOCK_PINNED_COUNT {
            assert!(cfg.pin_dock_item(
                Some(format!("App{}", i)),
                format!(r"C:\Apps\App{}.exe", i),
                String::new(),
                None
            ));
        }
        assert!(!cfg.pin_dock_item(
            Some("Overflow".to_string()),
            r"C:\Apps\Overflow.exe".to_string(),
            String::new(),
            None
        ));

        cfg.dock.pinned.push(DockPin {
            name: "Extra".to_string(),
            target: r"C:\Apps\Extra.exe".to_string(),
            args: String::new(),
            resolved_exe: None,
        });
        let (clean, warnings) = AppConfig::sanitize_loaded_with_warnings(cfg);
        assert_eq!(clean.dock.pinned.len(), MAX_DOCK_PINNED_COUNT);
        assert!(!warnings.is_empty());
    }

    #[test]
    fn config_dir_prefers_portable_then_cleardesk_then_legacy_rust_desk() {
        let root = std::env::temp_dir().join(format!("cleardesk_dir_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let exe_dir = root.join("bin");
        let roaming = root.join("roaming");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&roaming).unwrap();

        // 1. 全新环境默认使用 ClearDesk
        assert_eq!(
            resolve_config_dir(Some(&exe_dir), &roaming),
            roaming.join("ClearDesk")
        );

        // 2. 存在旧 rust-desk 配置时无缝沿用，避免丢失旧布局
        let legacy = roaming.join("rust-desk");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), b"{}").unwrap();
        assert_eq!(resolve_config_dir(Some(&exe_dir), &roaming), legacy);

        // 3. 新目录 ClearDesk 有配置时优先使用新目录
        let new_dir = roaming.join("ClearDesk");
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(new_dir.join("config.json"), b"{}").unwrap();
        assert_eq!(resolve_config_dir(Some(&exe_dir), &roaming), new_dir);

        // 4. 便携模式最高优先级
        fs::write(exe_dir.join("config.json"), b"{}").unwrap();
        assert_eq!(resolve_config_dir(Some(&exe_dir), &roaming), exe_dir);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn layout_snapshot_restores_desktop_layout_while_preserving_dock() {
        let dir = std::env::temp_dir().join(format!("rust_desk_snap_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let snap_file = dir.join("layout_snapshot.json");

        assert!(LayoutSnapshot::load_from_path(&snap_file).unwrap().is_none());

        let mut baseline = AppConfig {
            boxes: vec![DesktopBoxConfig {
                id: "box-1".to_string(),
                title: "核心工具".to_string(),
                mode: BoxMode::DesktopGroup,
                view_mode: ViewMode::List,
                accent: BoxAccent::Emerald,
                folder_path: None,
                extra_items: Vec::new(),
                items: vec![
                    ShortcutEntry {
                        name: "B".to_string(),
                        target: r"C:\Users\demo\Desktop\B.lnk".to_string(),
                    },
                    ShortcutEntry {
                        name: "A".to_string(),
                        target: r"C:\Users\demo\Desktop\A.lnk".to_string(),
                    },
                ],
                x: 42,
                y: 84,
                width: 340,
                height: 290,
                collapsed: true,
                icon_size: 36.0,
                opacity: 60,
                sort_by: SortBy::Manual,
                sort_ascending: true,
                folders_first: true,
                manual_order: Vec::new(),
                show_type_badge: false,
                show_item_count: false,
                show_extensions: false,
                show_dot_files: false,
            }],
            free_icons: vec![FreeIconConfig {
                id: "free-1".to_string(),
                target: r"C:\Users\demo\Desktop\Pinned.txt".to_string(),
                x: 610,
                y: 420,
            }],
            ..Default::default()
        };
        baseline.clock.y = 68;
        baseline.clock.locked = true;
        baseline.dock.bg_opacity = 0;

        let snap = LayoutSnapshot::capture_from(&baseline, "2026-12-19 12:50".to_string());
        snap.save_to_path(&snap_file).unwrap();

        // 模拟后续桌面被拖乱、并且用户在 Dock 新固定了一个软件
        let mut messed = baseline.clone();
        messed.boxes.clear();
        messed.free_icons.clear();
        messed.clock.y = 300;
        messed.clock.locked = false;
        messed.dock.bg_opacity = 50;
        messed.dock.pinned.push(DockPin {
            name: "NewApp".to_string(),
            target: r"C:\Apps\NewApp.exe".to_string(),
            args: String::new(),
            resolved_exe: Some(r"C:\Apps\NewApp.exe".to_string()),
        });
        let dock_pinned_after_add = messed.dock.pinned.len();

        // 恢复记忆布局：桌面完整还原，但 Dock 新固定软件和透明度原封不动保留！
        let loaded = LayoutSnapshot::load_from_path(&snap_file).unwrap().unwrap();
        assert_eq!(loaded.saved_at, "2026-12-19 12:50");
        loaded.apply_to(&mut messed);

        assert_eq!(messed.boxes.len(), 1);
        assert_eq!(messed.boxes[0].x, 42);
        assert_eq!(messed.boxes[0].y, 84);
        assert_eq!(messed.boxes[0].opacity, 60);
        assert!(messed.boxes[0].collapsed);
        assert_eq!(messed.boxes[0].items[0].name, "B");
        assert_eq!(messed.free_icons.len(), 1);
        assert_eq!(messed.free_icons[0].x, 610);
        assert_eq!(messed.clock.y, 68);
        assert!(messed.clock.locked);
        assert_eq!(messed.dock.bg_opacity, 50);
        assert_eq!(messed.dock.pinned.len(), dock_pinned_after_add);

        // 损坏快照文件应返回 Err 且不覆盖原文件
        fs::write(&snap_file, "{ bad json").unwrap();
        assert!(LayoutSnapshot::load_from_path(&snap_file).is_err());
        assert_eq!(fs::read_to_string(&snap_file).unwrap(), "{ bad json");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn layout_snapshot_save_rejects_oversized_free_icons_without_clobbering_previous_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "cleardesk_snap_limit_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let snap_file = dir.join("layout_snapshot.json");

        // 256 个自由图标正好在上限内，应保存并完整读回
        let ok_cfg = AppConfig {
            free_icons: (0..MAX_FREE_ICONS_COUNT)
                .map(|i| FreeIconConfig {
                    id: format!("free-{}", i),
                    target: format!(r"C:\Temp\item_{}.txt", i),
                    x: (i as i32) * 10,
                    y: 40,
                })
                .collect(),
            ..AppConfig::default()
        };
        let good_snap = LayoutSnapshot::capture_from(&ok_cfg, "2026-12-19 20:00".to_string());
        good_snap.save_to_path(&snap_file).unwrap();
        let good_bytes = fs::read(&snap_file).unwrap();
        let loaded = LayoutSnapshot::load_from_path(&snap_file).unwrap().unwrap();
        assert_eq!(loaded.free_icons.len(), MAX_FREE_ICONS_COUNT);

        // 257 个自由图标超限，必须拒绝写入并原样保留旧快照字节
        let mut over_cfg = ok_cfg;
        over_cfg.free_icons.push(FreeIconConfig {
            id: "free-overflow".to_string(),
            target: r"C:\Temp\item_overflow.txt".to_string(),
            x: 100,
            y: 100,
        });
        let bad_snap = LayoutSnapshot::capture_from(&over_cfg, "2026-12-19 20:05".to_string());
        assert!(bad_snap.save_to_path(&snap_file).is_err());
        assert_eq!(fs::read(&snap_file).unwrap(), good_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_valid_json_config_is_preserved_before_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "cleardesk_oversized_cfg_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        let mut orig = AppConfig::default();
        orig.clock.y = 321;
        let mut raw = serde_json::to_string(&orig).unwrap();
        let pad_len = (MAX_CONFIG_FILE_BYTES as usize + 1).saturating_sub(raw.len());
        raw.push_str(&" ".repeat(pad_len));
        assert_eq!(raw.len() as u64, MAX_CONFIG_FILE_BYTES + 1);
        fs::write(&cfg_file, raw.as_bytes()).unwrap();

        let report = AppConfig::load_from_path(&cfg_file);
        assert!(report.warning.is_some());
        assert_eq!(report.config.clock.y, ClockConfig::default().y);

        // 随后保存新配置时，超大原件必须有字节完全一致的 .corrupt*.bak 副本留存
        report.config.save_to_path(&cfg_file).unwrap();
        let bak = dir.join("config.json.corrupt.bak");
        assert!(bak.exists(), "超大原件应保留至 config.json.corrupt.bak");
        assert_eq!(fs::metadata(&bak).unwrap().len(), MAX_CONFIG_FILE_BYTES + 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_dir_with_only_backup_or_snapshot_is_still_detected_and_recovers_backup() {
        let root = std::env::temp_dir().join(format!(
            "cleardesk_legacy_bak_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let exe_dir = root.join("bin");
        let roaming = root.join("roaming");
        let legacy = roaming.join("rust-desk");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        let mut saved = AppConfig::default();
        saved.clock.y = 246;
        let json = serde_json::to_string_pretty(&saved).unwrap();
        fs::write(legacy.join("config.json.bak"), json.as_bytes()).unwrap();
        fs::write(legacy.join("layout_snapshot.json"), b"{}").unwrap();

        assert_eq!(resolve_config_dir(Some(&exe_dir), &roaming), legacy);

        let report = AppConfig::load_from_path(&legacy.join("config.json"));
        assert!(report.warning.is_some());
        assert!(!report.created_fresh);
        assert_eq!(report.config.clock.y, 246);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn created_fresh_is_only_true_when_neither_config_nor_backup_exists() {
        let dir = std::env::temp_dir().join(format!(
            "cleardesk_fresh_flag_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("config.json");

        // 1. 全新目录：created_fresh == true
        let r_fresh = AppConfig::load_from_path(&cfg_file);
        assert!(r_fresh.created_fresh);
        assert!(r_fresh.warning.is_none());

        // 2. 再次加载已存在的配置：created_fresh == false
        let r_existing = AppConfig::load_from_path(&cfg_file);
        assert!(!r_existing.created_fresh);

        // 3. 损坏 JSON 退回默认时也绝不误判为新机首次启动
        fs::write(&cfg_file, "{ broken").unwrap();
        let r_corrupt = AppConfig::load_from_path(&cfg_file);
        assert!(!r_corrupt.created_fresh);
        assert!(r_corrupt.warning.is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
