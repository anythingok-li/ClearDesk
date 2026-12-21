use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, PostMessageW, SetForegroundWindow, SetMenuItemInfoW,
    TrackPopupMenu, MENUITEMINFOW, MFS_CHECKED, MFS_DEFAULT, MFS_UNCHECKED, MFT_RADIOCHECK,
    MFT_STRING, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    MIIM_FTYPE, MIIM_STATE, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_TOPALIGN, WM_NULL,
};

use crate::win32::to_wide;
use crate::win32_raii::{activate_desktop_window, OwnedHMenu};

/// 声明式 Win32 右键菜单构建器（RAII 自动释放所有未挂载/已弹出菜单句柄，支持加粗默认项与单选圆点）
pub struct PopupMenuBuilder {
    menu: OwnedHMenu,
}

impl PopupMenuBuilder {
    pub fn new() -> Option<Self> {
        let raw = unsafe { CreatePopupMenu().ok()? };
        Some(Self {
            menu: OwnedHMenu(raw),
        })
    }

    pub fn item(&mut self, cmd_id: usize, label: &str) -> &mut Self {
        let w = to_wide(label);
        unsafe {
            let _ = AppendMenuW(self.menu.get(), MF_STRING, cmd_id, PCWSTR(w.as_ptr()));
        }
        self
    }

    pub fn item_enabled(&mut self, cmd_id: usize, label: &str, enabled: bool) -> &mut Self {
        let w = to_wide(label);
        let flags = if enabled {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        unsafe {
            let _ = AppendMenuW(self.menu.get(), flags, cmd_id, PCWSTR(w.as_ptr()));
        }
        self
    }

    pub fn default_item(&mut self, cmd_id: usize, label: &str) -> &mut Self {
        self.item(cmd_id, label);
        let mii = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_STATE,
            fState: MFS_DEFAULT,
            ..Default::default()
        };
        unsafe {
            let _ = SetMenuItemInfoW(self.menu.get(), cmd_id as u32, false, &mii);
        }
        self
    }

    pub fn checked(&mut self, cmd_id: usize, label: &str, is_checked: bool) -> &mut Self {
        let w = to_wide(label);
        let flags = MF_STRING | if is_checked { MF_CHECKED } else { MF_UNCHECKED };
        unsafe {
            let _ = AppendMenuW(self.menu.get(), flags, cmd_id, PCWSTR(w.as_ptr()));
        }
        self
    }

    pub fn radio(&mut self, cmd_id: usize, label: &str, selected: bool) -> &mut Self {
        self.item(cmd_id, label);
        let mii = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE | MIIM_STATE,
            fType: MFT_STRING | MFT_RADIOCHECK,
            fState: if selected { MFS_CHECKED } else { MFS_UNCHECKED },
            ..Default::default()
        };
        unsafe {
            let _ = SetMenuItemInfoW(self.menu.get(), cmd_id as u32, false, &mii);
        }
        self
    }

    pub fn separator(&mut self) -> &mut Self {
        unsafe {
            let _ = AppendMenuW(self.menu.get(), MF_SEPARATOR, 0, PCWSTR::null());
        }
        self
    }

    pub fn submenu(&mut self, title: &str, build: impl FnOnce(&mut PopupMenuBuilder)) -> &mut Self {
        let Some(mut sub) = PopupMenuBuilder::new() else {
            return self;
        };
        build(&mut sub);
        let w = to_wide(title);
        unsafe {
            let raw_sub = sub.menu.get();
            if AppendMenuW(self.menu.get(), MF_POPUP, raw_sub.0 as usize, PCWSTR(w.as_ptr()))
                .is_ok()
            {
                // 挂载成功后所有权移交给父菜单
                let _ = sub.menu.release();
            }
            // 若挂载失败，sub 在离开作用域时自动 DestroyMenu，零泄漏
        }
        self
    }

    pub fn track(&self, owner: HWND, pt: POINT, align_bottom: bool) -> usize {
        // 先放行 ALLOW_ACTIVATE_HWND 激活 owner，避免 WS_EX_NOACTIVATE 窗口拦截 SetForegroundWindow 导致菜单键盘与点外部关闭异常
        activate_desktop_window(owner);
        unsafe {
            let _ = SetForegroundWindow(owner);
            let valign = if align_bottom {
                TPM_BOTTOMALIGN
            } else {
                TPM_TOPALIGN
            };
            let cmd = TrackPopupMenu(
                self.menu.get(),
                TPM_LEFTALIGN | valign | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                owner,
                None,
            )
            .0 as usize;
            // MSDN KB135788：向 owner 投递 WM_NULL，确保带 WS_EX_NOACTIVATE / 托盘菜单点击外部可立即关闭
            let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
            cmd
        }
    }
}

/// 统一挂载「布局记忆」子菜单（供托盘 / 格子 / Dock 共同复用，消除越层依赖）
pub fn append_layout_memory_submenu(
    parent: &mut PopupMenuBuilder,
    saved_at: Option<&str>,
    cmd_save: usize,
    cmd_restore: usize,
) {
    let short_ts = saved_at.map(|s| s.get(5..).unwrap_or(s));
    let save_label = match short_ts {
        Some(ts) => format!("记忆当前桌面布局（覆盖 {}）", ts),
        None => "记忆当前桌面布局".to_string(),
    };
    let (restore_label, can_restore) = match short_ts {
        Some(ts) => (format!("恢复记忆布局（{}）", ts), true),
        None => ("恢复记忆布局（尚未记忆）".to_string(), false),
    };
    parent.submenu("布局记忆", |sub| {
        sub.item(cmd_save, &save_label);
        sub.item_enabled(cmd_restore, &restore_label, can_restore);
    });
}
