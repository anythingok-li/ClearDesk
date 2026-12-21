use std::collections::hash_map::DefaultHasher;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::util::normalize_path;
use crate::win32::to_wide;

/// 桌面目录（用户桌面 + 公共桌面）的统一 watcher tag
pub const DESKTOP_WATCHER_TAG: usize = 0;

/// 为指定文件夹路径生成稳定的非零 tag，用于局部精准刷新受影响的 Folder 格子
pub fn folder_watcher_tag(folder: &str) -> usize {
    let mut hasher = DefaultHasher::new();
    normalize_path(folder).hash(&mut hasher);
    let h = hasher.finish() as usize;
    if h == DESKTOP_WATCHER_TAG {
        1
    } else {
        h
    }
}

pub struct FolderWatcher {
    stop_event: HANDLE,
    alive: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FolderWatcher {
    pub fn start(
        folder: &str,
        coord_hwnd: HWND,
        notify_msg: u32,
        tag: usize,
        watch_last_write: bool,
    ) -> Option<Self> {
        if !Path::new(folder).is_dir() {
            return None;
        }
        unsafe {
            let stop_event = CreateEventW(None, true, false, PCWSTR::null()).ok()?;
            let stop_raw = stop_event.0 as usize;
            let coord_raw = coord_hwnd.0 as usize;
            let folder_owned = folder.to_string();
            let alive = Arc::new(AtomicBool::new(true));
            let alive_bg = alive.clone();

            let filter = if watch_last_write {
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
            } else {
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME
            };

            let join = thread::spawn(move || {
                let wide = to_wide(&folder_owned);
                let change_handle = match FindFirstChangeNotificationW(
                    PCWSTR(wide.as_ptr()),
                    false,
                    filter,
                ) {
                    Ok(h) if !h.is_invalid() => h,
                    _ => return,
                };

                let handles = [HANDLE(stop_raw as *mut c_void), change_handle];
                // 最小投递节流（50ms），避免高频下载/日志/编译写盘把主线程消息队列刷爆
                let min_interval = Duration::from_millis(50);
                let mut last_posted: Option<Instant> = None;
                loop {
                    let wait = WaitForMultipleObjects(&handles, false, INFINITE);
                    if wait.0 == 0 || !alive_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if wait.0 == 1 {
                        if FindNextChangeNotification(change_handle).is_err() {
                            if alive_bg.load(Ordering::Acquire) {
                                let _ = PostMessageW(
                                    HWND(coord_raw as *mut c_void),
                                    notify_msg,
                                    WPARAM(tag),
                                    LPARAM(0),
                                );
                            }
                            break;
                        }
                        let should_post = last_posted
                            .map(|t| t.elapsed() >= min_interval)
                            .unwrap_or(true);
                        if should_post && alive_bg.load(Ordering::Acquire) {
                            last_posted = Some(Instant::now());
                            let _ = PostMessageW(
                                HWND(coord_raw as *mut c_void),
                                notify_msg,
                                WPARAM(tag),
                                LPARAM(0),
                            );
                        }
                    } else {
                        break;
                    }
                }
                let _ = FindCloseChangeNotification(change_handle);
            });

            Some(Self {
                stop_event,
                alive,
                join: Some(join),
            })
        }
    }

    pub fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        unsafe {
            if !self.stop_event.0.is_null() {
                let _ = SetEvent(self.stop_event);
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        unsafe {
            if !self.stop_event.0.is_null() {
                let _ = CloseHandle(self.stop_event);
                self.stop_event = HANDLE::default();
            }
        }
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}
