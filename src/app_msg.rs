use windows::Win32::UI::WindowsAndMessaging::WM_APP;

// ============================================================================
// 全进程统一自定义消息 ID 表（避免跨文件撞号与重复语义）
// ============================================================================

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_WAKE_INSTANCE: u32 = WM_APP + 2;

pub const WM_APP_WINDOWS_CHANGED: u32 = WM_APP + 10;
pub const WM_APP_RAISE_BOXES: u32 = WM_APP + 11;
pub const WM_APP_TASKBAR_MOVED: u32 = WM_APP + 12;
pub const WM_APP_SINK_BOXES: u32 = WM_APP + 13;

/// wparam = watcher_tag（0 = 桌面目录，其余为具体 Folder 格子哈希 tag）
pub const WM_APP_FOLDER_CHANGED: u32 = WM_APP + 20;

pub const WM_APP_ORGANIZE_DESKTOP: u32 = WM_APP + 30;
pub const WM_APP_NEW_DESKTOP_GROUP: u32 = WM_APP + 31;
pub const WM_APP_NEW_FOLDER_BOX: u32 = WM_APP + 32;
pub const WM_APP_NEW_SHORTCUT_BOX: u32 = WM_APP + 33;
pub const WM_APP_TOGGLE_CLOCK: u32 = WM_APP + 34;

pub const WM_APP_SAVE_LAYOUT: u32 = WM_APP + 40;
pub const WM_APP_RESTORE_LAYOUT: u32 = WM_APP + 41;

/// 异步文件拖入/复制工作线程完成后回传主线程刷新
pub const WM_APP_ASYNC_DROP_DONE: u32 = WM_APP + 50;
/// 异步剪贴板粘贴工作线程完成后回传主线程刷新
pub const WM_APP_ASYNC_PASTE_DONE: u32 = WM_APP + 51;
/// GPU 设备丢失自愈恢复请求
pub const WM_APP_GPU_RECOVER: u32 = WM_APP + 52;
/// 后台配置保存线程结果回传
pub const WM_APP_CONFIG_SAVE_RESULT: u32 = WM_APP + 53;

// ============================================================================
// 全进程统一 Timer ID 命名空间（虽挂载于不同 HWND，仍集中编号避免歧义）
// ============================================================================

pub const TIMER_DOCK_ANIM: usize = 1;
pub const TIMER_DOCK_DEMOTE_Z: usize = 2;

pub const TIMER_DEBOUNCE_WINDOWS: usize = 10;
pub const TIMER_DEBOUNCE_FOLDERS: usize = 11;
pub const TIMER_TASKBAR_POLL: usize = 12;
pub const TIMER_IDLE_TRIM: usize = 13;
pub const TIMER_TRAY_RETRY: usize = 14;
pub const TIMER_SELECTION_WATCH: usize = 15;
pub const TIMER_DEBOUNCE_CONFIG_SAVE: usize = 16;
pub const TIMER_ZORDER_RECHECK: usize = 17;
pub const TIMER_ZORDER_RECHECK_LATE: usize = 18;
pub const TIMER_PRUNE_GRACE: usize = 19;
pub const TIMER_FULLSCREEN_WATCH: usize = 20;

pub const TIMER_BOX_AUTOSCROLL: usize = 41;

pub const TIMER_CLOCK_TICK: usize = 51;
pub const TIMER_HEADER_TIP_DELAY: usize = 61;
pub const TIMER_INLINE_EDIT_WATCH: usize = 71;
