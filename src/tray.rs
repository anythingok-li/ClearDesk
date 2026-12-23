use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, GetSystemMetrics, LoadImageW, RegisterWindowMessageW, HICON,
    ICONINFO, IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXSMICON, SM_CYSMICON,
};

use crate::app_msg::WM_APP_TRAY;
use crate::ui::menu::{append_layout_memory_submenu, PopupMenuBuilder};
use crate::win32::{is_autostart_enabled, is_desktop_icons_visible, to_wide};
use crate::win32_raii::OwnedGdiObj;

const TRAY_UID: u32 = 1;

pub fn register_taskbar_created_msg() -> u32 {
    let w = to_wide("TaskbarCreated");
    unsafe { RegisterWindowMessageW(PCWSTR(w.as_ptr())) }
}

pub enum TrayAction {
    None,
    OrganizeDesktop,
    ClearOrganized,
    SaveLayout,
    RestoreLayout,
    ToggleNativeDesktopIcons,
    NewDesktopGroupBox,
    NewFolderBox,
    NewShortcutBox,
    ToggleBoxes,
    ToggleDock,
    DockResetPosition,
    DockToggleTopmost,
    DockToggleLock,
    ToggleClock,
    ToggleRecycleBin,
    CollapseAllBoxes,
    ExpandAllBoxes,
    OpenConfigDir,
    RefreshAll,
    ToggleAutostart,
    Exit,
}

pub struct TrayIcon {
    hwnd: HWND,
    hicon: HICON,
    added: bool,
}

impl TrayIcon {
    fn build_nid(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.hicon,
            ..Default::default()
        };
        let tip = to_wide("澄格 ClearDesk — 桌面格子与 Dock");
        let n = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        nid
    }

    pub fn new(hwnd: HWND) -> Result<Self, String> {
        let hicon = load_embedded_tray_icon().or_else(|_| create_builtin_tray_icon())?;
        let mut tray = Self {
            hwnd,
            hicon,
            added: false,
        };
        let _ = tray.re_add();
        Ok(tray)
    }

    pub fn is_registered(&self) -> bool {
        self.added
    }

    pub fn re_add(&mut self) -> bool {
        let nid = self.build_nid();
        unsafe {
            // 先尝试 NIM_MODIFY：若 Explorer 刷新但托盘图标仍在，直接确认存在不误清 self.added，杜绝退出遗留僵尸图标
            if Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                self.added = true;
                return true;
            }
            let ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            self.added = ok;
            ok
        }
    }

    /// DPI 变化时按最新 `SM_CXSMICON` 重建托盘图标并刷新，避免缩放后发糊
    pub fn refresh_icon_for_dpi(&mut self) {
        if let Ok(new_icon) = load_embedded_tray_icon().or_else(|_| create_builtin_tray_icon()) {
            let old = self.hicon;
            self.hicon = new_icon;
            if self.added {
                let nid = self.build_nid();
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            }
            if !old.0.is_null() {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            if self.added {
                let nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: TRAY_UID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            if !self.hicon.0.is_null() {
                let _ = DestroyIcon(self.hicon);
            }
        }
    }
}

/// 系统托盘右键菜单（精简至 10 项顶层、统一勾选口径与「格子」术语、破坏性重置下沉隔离）
pub fn show_tray_menu(
    hwnd: HWND,
    boxes_visible: bool,
    dock_visible: bool,
    dock_topmost: bool,
    dock_locked: bool,
    clock_visible: bool,
    recycle_bin_visible: bool,
    has_organized: bool,
    saved_layout_at: Option<&str>,
) -> TrayAction {
    let mut pt = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
    }

    let Some(mut menu) = PopupMenuBuilder::new() else {
        return TrayAction::None;
    };

    const CMD_ORGANIZE: usize = 10;
    const CMD_NEW_DESKTOP_GROUP: usize = 13;
    const CMD_NEW_FOLDER_BOX: usize = 1;
    const CMD_NEW_SHORTCUT_BOX: usize = 2;
    const CMD_SAVE_LAYOUT: usize = 14;
    const CMD_RESTORE_LAYOUT: usize = 15;
    const CMD_TOGGLE_BOXES: usize = 3;
    const CMD_TOGGLE_DOCK: usize = 4;
    const CMD_DOCK_RESET_POS: usize = 41;
    const CMD_DOCK_TOPMOST: usize = 42;
    const CMD_DOCK_LOCK: usize = 43;
    const CMD_TOGGLE_CLOCK: usize = 8;
    const CMD_TOGGLE_RECYCLE_BIN: usize = 9;
    const CMD_TOGGLE_NATIVE_ICONS: usize = 12;
    const CMD_REFRESH: usize = 5;
    const CMD_COLLAPSE_ALL: usize = 20;
    const CMD_EXPAND_ALL: usize = 21;
    const CMD_OPEN_CFG_DIR: usize = 22;
    const CMD_CLEAR_ORG: usize = 11;
    const CMD_AUTOSTART: usize = 6;
    const CMD_EXIT: usize = 99;

    let native_vis = is_desktop_icons_visible();

    menu.item(CMD_ORGANIZE, "一键整理桌面");
    menu.submenu("新建格子", |sub| {
        sub.item(CMD_NEW_DESKTOP_GROUP, "桌面分组格子…");
        sub.item(CMD_NEW_FOLDER_BOX, "文件夹映射格子…");
        sub.item(CMD_NEW_SHORTCUT_BOX, "纯快捷方式格子");
    });
    append_layout_memory_submenu(&mut menu, saved_layout_at, CMD_SAVE_LAYOUT, CMD_RESTORE_LAYOUT);
    menu.separator();
    menu.checked(CMD_TOGGLE_BOXES, "显示桌面格子", boxes_visible);
    menu.checked(CMD_TOGGLE_DOCK, "显示悬浮 Dock", dock_visible);
    menu.submenu("Dock 快捷设置", |sub| {
        sub.checked(CMD_DOCK_TOPMOST, "始终置顶（全屏自动避让）", dock_topmost);
        sub.checked(CMD_DOCK_LOCK, "锁定 Dock 位置", dock_locked);
        sub.separator();
        sub.item(CMD_DOCK_RESET_POS, "重置 Dock 到屏幕正下方");
    });
    menu.checked(CMD_TOGGLE_CLOCK, "显示桌面时钟", clock_visible);
    menu.checked(CMD_TOGGLE_RECYCLE_BIN, "显示回收站", recycle_bin_visible);
    menu.checked(CMD_TOGGLE_NATIVE_ICONS, "显示系统原生图标", native_vis);
    menu.separator();
    menu.item(CMD_REFRESH, "刷新窗口与目录");
    menu.submenu("更多工具", |sub| {
        sub.item(CMD_COLLAPSE_ALL, "全部折叠格子");
        sub.item(CMD_EXPAND_ALL, "全部展开格子");
        sub.item(CMD_OPEN_CFG_DIR, "打开配置目录");
        sub.separator();
        sub.item_enabled(CMD_CLEAR_ORG, "清除桌面整理分组…", has_organized);
    });
    menu.separator();
    menu.checked(CMD_AUTOSTART, "开机自动启动", is_autostart_enabled());
    menu.separator();
    menu.item(CMD_EXIT, "退出澄格 ClearDesk");

    match menu.track(hwnd, pt, true) {
        CMD_ORGANIZE => TrayAction::OrganizeDesktop,
        CMD_CLEAR_ORG => TrayAction::ClearOrganized,
        CMD_SAVE_LAYOUT => TrayAction::SaveLayout,
        CMD_RESTORE_LAYOUT => TrayAction::RestoreLayout,
        CMD_TOGGLE_NATIVE_ICONS => TrayAction::ToggleNativeDesktopIcons,
        CMD_NEW_DESKTOP_GROUP => TrayAction::NewDesktopGroupBox,
        CMD_NEW_FOLDER_BOX => TrayAction::NewFolderBox,
        CMD_NEW_SHORTCUT_BOX => TrayAction::NewShortcutBox,
        CMD_TOGGLE_BOXES => TrayAction::ToggleBoxes,
        CMD_TOGGLE_DOCK => TrayAction::ToggleDock,
        CMD_DOCK_RESET_POS => TrayAction::DockResetPosition,
        CMD_DOCK_TOPMOST => TrayAction::DockToggleTopmost,
        CMD_DOCK_LOCK => TrayAction::DockToggleLock,
        CMD_TOGGLE_CLOCK => TrayAction::ToggleClock,
        CMD_TOGGLE_RECYCLE_BIN => TrayAction::ToggleRecycleBin,
        CMD_COLLAPSE_ALL => TrayAction::CollapseAllBoxes,
        CMD_EXPAND_ALL => TrayAction::ExpandAllBoxes,
        CMD_OPEN_CFG_DIR => TrayAction::OpenConfigDir,
        CMD_REFRESH => TrayAction::RefreshAll,
        CMD_AUTOSTART => TrayAction::ToggleAutostart,
        CMD_EXIT => TrayAction::Exit,
        _ => TrayAction::None,
    }
}

fn load_embedded_tray_icon() -> Result<HICON, String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW 失败: {:?}", e))?;
        let cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let cy = GetSystemMetrics(SM_CYSMICON).max(16);
        let handle = LoadImageW(
            hinst,
            crate::win32_raii::make_int_resource(1),
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        )
        .map_err(|e| format!("LoadImageW 失败: {:?}", e))?;
        if handle.0.is_null() {
            return Err("LoadImageW 返回空句柄".to_string());
        }
        Ok(HICON(handle.0))
    }
}

fn create_builtin_tray_icon() -> Result<HICON, String> {
    const SZ: i32 = 32;
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SZ,
                biHeight: -SZ,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm_color: HBITMAP = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection 失败: {:?}", e))?;
        let _color_guard = OwnedGdiObj(hbm_color.into());
        if bits.is_null() {
            return Err("CreateDIBSection 返回空像素指针".to_string());
        }
        let slice = std::slice::from_raw_parts_mut(bits as *mut u8, (SZ * SZ * 4) as usize);

        for y in 0..SZ {
            for x in 0..SZ {
                let idx = ((y * SZ + x) * 4) as usize;
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let pad = 2.0f32;
                let rad = 7.0f32;
                let cx = fx.clamp(pad + rad, SZ as f32 - pad - rad);
                let cy = fy.clamp(pad + rad, SZ as f32 - pad - rad);
                let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();

                if dist <= rad {
                    let t = (fx + fy) / (SZ as f32 * 2.0);
                    let mut r = (36.0 + t * 44.0) as u8;
                    let mut g = (118.0 + t * 72.0) as u8;
                    let mut b = (232.0 + t * 18.0) as u8;
                    let a = 245u8;

                    let in_box1 = (7..=14).contains(&x) && (7..=16).contains(&y);
                    let in_box2 = (17..=24).contains(&x) && (7..=16).contains(&y);
                    let in_dock = (6..=25).contains(&x) && (21..=25).contains(&y);
                    if in_box1 || in_box2 || in_dock {
                        r = 245;
                        g = 248;
                        b = 255;
                    }
                    slice[idx] = b;
                    slice[idx + 1] = g;
                    slice[idx + 2] = r;
                    slice[idx + 3] = a;
                } else {
                    slice[idx..idx + 4].fill(0);
                }
            }
        }

        let mask_bytes = vec![0u8; ((SZ * SZ) / 8) as usize];
        let hbm_mask = CreateBitmap(SZ, SZ, 1, 1, Some(mask_bytes.as_ptr() as *const c_void));
        if hbm_mask.0.is_null() {
            return Err("CreateBitmap 失败".to_string());
        }
        let _mask_guard = OwnedGdiObj(hbm_mask.into());

        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        CreateIconIndirect(&ii).map_err(|e| format!("CreateIconIndirect 失败: {:?}", e))
    }
}
