use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{Interface, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::{
    EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE};
use windows::Win32::System::Registry::{
    RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ, REG_BINARY,
    REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_SFUIObject, IContextMenu, IContextMenu2, IContextMenu3, ILCreateFromPathW, ILFree,
    IShellItem, SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists, SHFileOperationW,
    ShellExecuteExW, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO,
    CMINVOKECOMMANDINFOEX, DROPFILES, FOF_ALLOWUNDO, FOF_MULTIDESTFILES, FOF_NOCONFIRMATION,
    FOF_RENAMEONCOLLISION, FOF_WANTNUKEWARNING, FO_COPY, FO_DELETE, FO_MOVE, HDROP,
    SEE_MASK_INVOKEIDLIST, SEE_MASK_UNICODE, SHELLEXECUTEINFOW, SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, PostMessageW, SetForegroundWindow,
    TrackPopupMenu, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    WM_NULL,
};

use crate::util::{normalize_path, validate_windows_filename};
use crate::win32::{confirm_dialog, extract_dropped_files, from_wide_slice, to_wide, unique_dest_path};
use crate::win32_raii::{
    catch_wndproc, register_window_class, ClipboardGuard, OwnedHMenu, OwnedHwnd, OwnedRegKey,
};

const CF_UNICODETEXT_FMT: u32 = 13;
const CF_HDROP_FMT: u32 = 15;
const MAX_SHELL_NEW_REG_BYTES: u32 = 64 * 1024;
const NATIVE_MENU_HOST_CLASS: &str = "RustDeskNativeShellMenuHostClass";

// ============================================================================
// 1. Windows 原生文件剪贴板（安全长度校验 + RAII + 防内嵌 NUL）
// ============================================================================

pub fn clipboard_set_files(owner: HWND, paths: &[String], is_cut: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    unsafe {
        if OpenClipboard(owner).is_err() {
            return false;
        }
        let _clip = ClipboardGuard;
        if EmptyClipboard().is_err() {
            return false;
        }

        let mut wide_paths: Vec<u16> = Vec::new();
        for p in paths {
            for c in p.encode_utf16() {
                if c != 0 {
                    wide_paths.push(c);
                }
            }
            wide_paths.push(0);
        }
        wide_paths.push(0);

        let header_size = std::mem::size_of::<DROPFILES>();
        let data_bytes = wide_paths.len() * std::mem::size_of::<u16>();
        let total = header_size + data_bytes;

        let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, total) {
            let ptr = GlobalLock(hmem) as *mut u8;
            if !ptr.is_null() {
                let df = ptr as *mut DROPFILES;
                (*df).pFiles = header_size as u32;
                (*df).pt = POINT { x: 0, y: 0 };
                (*df).fNC = false.into();
                (*df).fWide = true.into();
                std::ptr::copy_nonoverlapping(
                    wide_paths.as_ptr() as *const u8,
                    ptr.add(header_size),
                    data_bytes,
                );
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(CF_HDROP_FMT, windows::Win32::Foundation::HANDLE(hmem.0))
                    .is_ok()
                {
                    true
                } else {
                    let _ = GlobalFree(hmem);
                    false
                }
            } else {
                let _ = GlobalFree(hmem);
                false
            }
        } else {
            false
        };

        if ok {
            let fmt_name = to_wide("Preferred DropEffect");
            let drop_fmt = RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr()));
            if drop_fmt != 0 {
                if let Ok(heff) = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<u32>()) {
                    let eptr = GlobalLock(heff) as *mut u32;
                    if !eptr.is_null() {
                        std::ptr::write_unaligned(
                            eptr,
                            if is_cut {
                                DROPEFFECT_MOVE.0
                            } else {
                                DROPEFFECT_COPY.0
                            },
                        );
                        let _ = GlobalUnlock(heff);
                        if SetClipboardData(drop_fmt, windows::Win32::Foundation::HANDLE(heff.0))
                            .is_err()
                        {
                            let _ = GlobalFree(heff);
                        }
                    } else {
                        let _ = GlobalFree(heff);
                    }
                }
            }
        }

        ok
    }
}

/// 按 Windows 11 资源管理器「复制文件地址」原生格式拼接路径：
/// 每个路径两侧加英文双引号，多选时以 CRLF (`\r\n`) 逐行分隔，同时过滤空串与内嵌控制换行/NUL。
pub fn format_quoted_paths_for_clipboard(paths: &[String]) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(paths.len());
    for raw in paths {
        let clean: String = raw
            .chars()
            .filter(|&c| c != '\0' && c != '\r' && c != '\n')
            .collect();
        let trimmed = clean.trim();
        if !trimmed.is_empty() {
            lines.push(format!("\"{}\"", trimmed));
        }
    }
    lines.join("\r\n")
}

/// 写入 UTF-16 纯文本到系统剪贴板 (`CF_UNICODETEXT`)，安全防内嵌 NUL 与内存泄漏
pub fn clipboard_set_unicode_text(owner: HWND, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    unsafe {
        if OpenClipboard(owner).is_err() {
            return false;
        }
        let _clip = ClipboardGuard;
        if EmptyClipboard().is_err() {
            return false;
        }

        let mut wide: Vec<u16> = text.encode_utf16().filter(|&c| c != 0).collect();
        wide.push(0);
        let bytes = wide.len() * std::mem::size_of::<u16>();

        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
            let ptr = GlobalLock(hmem) as *mut u8;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr, bytes);
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(CF_UNICODETEXT_FMT, windows::Win32::Foundation::HANDLE(hmem.0))
                    .is_ok()
                {
                    return true;
                }
            }
            let _ = GlobalFree(hmem);
        }
        false
    }
}

/// 将一个或多个文件路径以 Windows 11 原生带双引号格式写入剪贴板
pub fn clipboard_set_quoted_paths(owner: HWND, paths: &[String]) -> bool {
    let formatted = format_quoted_paths_for_clipboard(paths);
    if formatted.is_empty() {
        return false;
    }
    clipboard_set_unicode_text(owner, &formatted)
}

pub fn clear_clipboard(owner: HWND) {
    unsafe {
        if OpenClipboard(owner).is_ok() {
            let _clip = ClipboardGuard;
            let _ = EmptyClipboard();
        }
    }
}

pub fn clipboard_has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok() }
}

/// 读取剪贴板里的文件路径和是否为剪切模式（严格校验 GlobalSize 并使用 read_unaligned 防越界读 UB）
pub fn clipboard_get_files() -> (Vec<String>, bool) {
    let mut files = Vec::new();
    let mut is_cut = false;
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP_FMT).is_err() {
            return (files, false);
        }
        if OpenClipboard(HWND::default()).is_err() {
            return (files, false);
        }
        let _clip = ClipboardGuard;

        if let Ok(handle) = GetClipboardData(CF_HDROP_FMT) {
            files = extract_dropped_files(HDROP(handle.0));
        }

        let fmt_name = to_wide("Preferred DropEffect");
        let drop_fmt = RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr()));
        if drop_fmt != 0 {
            if let Ok(h) = GetClipboardData(drop_fmt) {
                let hglob = HGLOBAL(h.0);
                if GlobalSize(hglob) >= std::mem::size_of::<u32>() {
                    let ptr = GlobalLock(hglob) as *const u32;
                    if !ptr.is_null() {
                        let effect = std::ptr::read_unaligned(ptr);
                        is_cut = (effect & DROPEFFECT_MOVE.0) != 0;
                        let _ = GlobalUnlock(hglob);
                    }
                }
            }
        }
    }
    (files, is_cut)
}

pub struct BatchCopyMoveResult {
    pub created: Vec<String>,
    pub failed_count: usize,
}

/// 批量将文件列表复制/移动到目标目录：
/// - 把所有待操作源与唯一目标打包进单次 `SHFileOperationW(FOF_MULTIDESTFILES)`，
///   仅显示 1 次系统进度窗并合并为 1 条资源管理器撤销记录，绝不覆盖已有文件；
/// - 供后台异步工作线程调用以彻底消除主线程假死。
pub fn copy_or_move_files_batch(
    owner: HWND,
    sources: &[String],
    dest_dir: &Path,
    is_cut: bool,
) -> BatchCopyMoveResult {
    if sources.is_empty() || !dest_dir.is_dir() {
        return BatchCopyMoveResult {
            created: Vec::new(),
            failed_count: sources.len(),
        };
    }

    let dest_dir_norm = normalize_path(&dest_dir.to_string_lossy());
    let mut created = Vec::new();
    let mut failed_count = 0usize;
    let mut batch_pairs: Vec<(String, PathBuf)> = Vec::new();
    let mut reserved_dests = std::collections::HashSet::new();

    for src_str in sources {
        let src = PathBuf::from(src_str);
        if !src.exists() {
            failed_count += 1;
            continue;
        }
        if is_cut {
            if let Some(parent) = src.parent() {
                if normalize_path(&parent.to_string_lossy()) == dest_dir_norm {
                    created.push(src_str.clone());
                    continue;
                }
            }
        }
        let Some(fname) = src.file_name() else {
            failed_count += 1;
            continue;
        };
        let mut dest = match unique_dest_path(dest_dir, fname) {
            Ok(d) => d,
            Err(_) => {
                failed_count += 1;
                continue;
            }
        };
        // 同批有来自不同源目录但同名的文件时，错开目标路径避免互相撞名
        let mut extra = 1usize;
        while !reserved_dests.insert(normalize_path(&dest.to_string_lossy())) {
            let stem = Path::new(fname)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("item");
            let ext = Path::new(fname)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let candidate_name = if ext.is_empty() {
                format!("{} ({})", stem, extra)
            } else {
                format!("{} ({}).{}", stem, extra, ext)
            };
            let cand = dest_dir.join(candidate_name);
            extra += 1;
            if !cand.exists() {
                dest = cand;
            }
            if extra > 10_000 {
                break;
            }
        }
        batch_pairs.push((src_str.clone(), dest));
    }

    if !batch_pairs.is_empty() {
        let mut from: Vec<u16> = Vec::new();
        let mut to: Vec<u16> = Vec::new();
        for (src_s, dst_p) in &batch_pairs {
            from.extend(src_s.encode_utf16().filter(|&c| c != 0));
            from.push(0);
            let dst_s = dst_p.to_string_lossy();
            to.extend(dst_s.encode_utf16().filter(|&c| c != 0));
            to.push(0);
        }
        from.push(0);
        to.push(0);

        let flags = if batch_pairs.len() > 1 {
            FOF_MULTIDESTFILES | FOF_RENAMEONCOLLISION | FOF_ALLOWUNDO | FOF_NOCONFIRMATION
        } else {
            FOF_RENAMEONCOLLISION | FOF_ALLOWUNDO | FOF_NOCONFIRMATION
        };
        let mut op = SHFILEOPSTRUCTW {
            hwnd: owner,
            wFunc: if is_cut { FO_MOVE } else { FO_COPY },
            pFrom: PCWSTR(from.as_ptr()),
            pTo: PCWSTR(to.as_ptr()),
            fFlags: flags.0 as u16,
            fAnyOperationsAborted: false.into(),
            hNameMappings: std::ptr::null_mut(),
            lpszProgressTitle: PCWSTR::null(),
        };
        let ok = unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() };
        for (_, dst_p) in &batch_pairs {
            if dst_p.exists() {
                created.push(dst_p.to_string_lossy().to_string());
            } else if !ok {
                failed_count += 1;
            }
        }
    }

    BatchCopyMoveResult {
        created,
        failed_count,
    }
}

/// 将指定文件列表复制/移动到目标目录（支持跨盘文件与文件夹，绝不覆盖原文件）
pub fn copy_or_move_files_into(
    owner: HWND,
    sources: &[String],
    dest_dir: &Path,
    is_cut: bool,
) -> Vec<String> {
    copy_or_move_files_batch(owner, sources, dest_dir, is_cut).created
}

// ============================================================================
// 2. 安全删除到回收站 / 文件属性 / 完整 IContextMenu2/3 原生右键菜单
// ============================================================================

/// 批量移到系统回收站：
/// - 单文件直接移入回收站（保留零打扰手感；过大/无回收站由 `FOF_WANTNUKEWARNING` 强制弹窗）
/// - 多项或含非空文件夹时预先弹出一次汇总确认，杜绝误删及连环弹窗
pub fn recycle_files_batch(owner: HWND, paths: &[String]) -> bool {
    recycle_files_batch_impl(owner, paths, false)
}

/// 已由上层完成统一混选确认后，跳过重复弹窗直接执行回收站操作
pub fn recycle_files_batch_preconfirmed(owner: HWND, paths: &[String]) -> bool {
    recycle_files_batch_impl(owner, paths, true)
}

fn recycle_files_batch_impl(owner: HWND, paths: &[String], skip_confirm: bool) -> bool {
    let existing: Vec<&str> = paths
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty() && !s.contains('\0') && fs::symlink_metadata(s).is_ok())
        .collect();
    if existing.is_empty() {
        return false;
    }

    let non_empty_dirs: Vec<&str> = existing
        .iter()
        .copied()
        .filter(|s| {
            let p = Path::new(s);
            p.is_dir()
                && fs::read_dir(p)
                    .map(|mut rd| rd.next().is_some())
                    .unwrap_or(false)
        })
        .collect();

    if !skip_confirm && existing.len() > 1 {
        let preview: Vec<String> = existing
            .iter()
            .take(5)
            .map(|s| {
                Path::new(s)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(s)
                    .to_string()
            })
            .collect();
        let mut msg = format!(
            "确定要将所选的 {} 项移到回收站吗？\n\n{}",
            existing.len(),
            preview.join("\n")
        );
        if existing.len() > 5 {
            msg.push_str(&format!("\n…等共 {} 项", existing.len()));
        }
        if !non_empty_dirs.is_empty() {
            msg.push_str(&format!(
                "\n\n注意：其中包含 {} 个非空文件夹及其全部内容。",
                non_empty_dirs.len()
            ));
        }
        if !confirm_dialog(owner, "确认批量删除", &msg) {
            return false;
        }
    } else if !skip_confirm {
        if let Some(&dir) = non_empty_dirs.first() {
            let p = Path::new(dir);
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or(dir);
            let ok = confirm_dialog(
                owner,
                "确认删除文件夹",
                &format!(
                    "确定要将非空文件夹「{}」及其全部内容移到回收站吗？\n\n{}",
                    name, dir
                ),
            );
            if !ok {
                return false;
            }
        }
    }

    let mut from: Vec<u16> = Vec::new();
    for s in &existing {
        from.extend(s.encode_utf16().filter(|&c| c != 0));
        from.push(0);
    }
    from.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING).0 as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

pub fn recycle_file(owner: HWND, path: &str) -> bool {
    recycle_files_batch(owner, &[path.to_string()])
}

pub fn show_file_properties(owner: HWND, path: &str) {
    let verb = to_wide("properties");
    let file = to_wide(path);
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd: owner,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut sei);
    }
}

struct ActiveShellMenu {
    cm2: Option<IContextMenu2>,
    cm3: Option<IContextMenu3>,
}

thread_local! {
    static ACTIVE_SHELL_MENU: RefCell<Option<ActiveShellMenu>> = const { RefCell::new(None) };
}

unsafe extern "system" fn native_menu_host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || {
        match msg {
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM => {
                let handled = ACTIVE_SHELL_MENU.with(|cell| {
                    let Ok(guard) = cell.try_borrow() else {
                        return false;
                    };
                    let Some(active) = guard.as_ref() else {
                        return false;
                    };
                    if let Some(cm3) = &active.cm3 {
                        let _ = cm3.HandleMenuMsg2(msg, wparam, lparam, None);
                        return true;
                    }
                    if let Some(cm2) = &active.cm2 {
                        let _ = cm2.HandleMenuMsg(msg, wparam, lparam);
                        return true;
                    }
                    false
                });
                if handled {
                    return LRESULT(0);
                }
            }
            WM_MENUCHAR => {
                let out = ACTIVE_SHELL_MENU.with(|cell| {
                    let Ok(guard) = cell.try_borrow() else {
                        return None;
                    };
                    let cm3 = guard.as_ref()?.cm3.as_ref()?;
                    let mut res = LRESULT(0);
                    cm3.HandleMenuMsg2(msg, wparam, lparam, Some(&mut res))
                        .ok()
                        .map(|_| res)
                });
                if let Some(r) = out {
                    return r;
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    })
}

/// 呼出完整 Windows 原生右键菜单（支持单选与多选，通过临时宿主窗转发 `IContextMenu2`/`IContextMenu3`，
/// 修复“发送到”、7-Zip、Git 等扩展子菜单空白问题，并改用 `CMINVOKECOMMANDINFOEX` Unicode）。
pub fn show_native_shell_context_menu(owner: HWND, path: &str, pt: POINT) {
    show_native_shell_context_menu_many(owner, &[path.to_string()], pt);
}

pub fn show_native_shell_context_menu_many(owner: HWND, paths: &[String], pt: POINT) {
    let valid: Vec<&str> = paths
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty() && !s.contains('\0') && Path::new(s).exists())
        .collect();
    if valid.is_empty() {
        return;
    }
    unsafe {
        let ctx_menu: IContextMenu = if valid.len() == 1 {
            let wide = to_wide(valid[0]);
            let Ok(item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
            else {
                return;
            };
            let Ok(cm) = item.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
                return;
            };
            cm
        } else {
            struct PidlGuard(Vec<*mut ITEMIDLIST>);
            impl Drop for PidlGuard {
                fn drop(&mut self) {
                    for pidl in self.0.drain(..) {
                        unsafe {
                            ILFree(Some(pidl as *const ITEMIDLIST));
                        }
                    }
                }
            }
            let mut pidls = PidlGuard(Vec::with_capacity(valid.len()));
            for p in &valid {
                let wide = to_wide(p);
                let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
                if !pidl.is_null() {
                    pidls.0.push(pidl);
                }
            }
            if pidls.0.is_empty() {
                return;
            }
            let const_pidls: Vec<*const ITEMIDLIST> = pidls
                .0
                .iter()
                .map(|&p| p as *const ITEMIDLIST)
                .collect();
            let Ok(arr) = SHCreateShellItemArrayFromIDLists(&const_pidls) else {
                return;
            };
            let Ok(cm) = arr.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
                return;
            };
            cm
        };
        let Ok(hmenu_raw) = CreatePopupMenu() else {
            return;
        };
        let hmenu = OwnedHMenu(hmenu_raw);

        let shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
        let query_flags = if shift_down {
            CMF_NORMAL | CMF_EXTENDEDVERBS
        } else {
            CMF_NORMAL
        };
        if ctx_menu
            .QueryContextMenu(hmenu.get(), 0, 1, 0x7FFF, query_flags)
            .is_err()
        {
            return;
        }

        register_window_class(
            NATIVE_MENU_HOST_CLASS,
            Some(native_menu_host_proc),
            Default::default(),
            false,
        );
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(NATIVE_MENU_HOST_CLASS);
        let host_opt = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            owner,
            None,
            hinst,
            None,
        )
        .ok()
        .map(OwnedHwnd);
        let track_hwnd = host_opt.as_ref().map(|h| h.get()).unwrap_or(owner);

        let cm3 = ctx_menu.cast::<IContextMenu3>().ok();
        let cm2 = ctx_menu.cast::<IContextMenu2>().ok();
        ACTIVE_SHELL_MENU.with(|c| {
            *c.borrow_mut() = Some(ActiveShellMenu { cm2, cm3 });
        });

        let _ = SetForegroundWindow(track_hwnd);
        let cmd = TrackPopupMenu(
            hmenu.get(),
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            track_hwnd,
            None,
        )
        .0 as u32;
        let _ = PostMessageW(track_hwnd, WM_NULL, WPARAM(0), LPARAM(0));

        ACTIVE_SHELL_MENU.with(|c| {
            *c.borrow_mut() = None;
        });

        if cmd >= 1 {
            let offset = (cmd - 1) as usize;
            let ici_ex = CMINVOKECOMMANDINFOEX {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: SEE_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                hwnd: owner,
                lpVerb: PCSTR(offset as *const u8),
                lpVerbW: PCWSTR(offset as *const u16),
                lpParameters: PCSTR::null(),
                lpParametersW: PCWSTR::null(),
                lpDirectory: PCSTR::null(),
                lpDirectoryW: PCWSTR::null(),
                lpTitle: PCSTR::null(),
                lpTitleW: PCWSTR::null(),
                nShow: SW_SHOWNORMAL.0,
                dwHotKey: 0,
                hIcon: Default::default(),
                ptInvoke: pt,
            };
            let _ = ctx_menu.InvokeCommand(&ici_ex as *const _ as *const CMINVOKECOMMANDINFO);
        }
    }
}

// ============================================================================
// 3. 动态读取并缓存本机 Windows 桌面「新建」ShellNew 模板
// ============================================================================

#[derive(Debug, Clone)]
pub enum NewItemKind {
    Folder,
    EmptyFile { ext: String },
    CopyTemplate { ext: String, template_path: PathBuf },
    BinaryData { ext: String, bytes: Vec<u8> },
}

#[derive(Debug, Clone)]
pub struct NewItemTemplate {
    pub label: String,
    pub default_name: String,
    pub kind: NewItemKind,
}

/// 缓存探测结果（避免每次右键打开格子菜单都重新扫描注册表）
pub fn discover_new_item_templates() -> Vec<NewItemTemplate> {
    static CACHE: OnceLock<Vec<NewItemTemplate>> = OnceLock::new();
    CACHE.get_or_init(discover_new_item_templates_uncached).clone()
}

fn discover_new_item_templates_uncached() -> Vec<NewItemTemplate> {
    let mut list = vec![
        NewItemTemplate {
            label: "文件夹".to_string(),
            default_name: "新建文件夹".to_string(),
            kind: NewItemKind::Folder,
        },
        NewItemTemplate {
            label: "文本文档 (.txt)".to_string(),
            default_name: "新建文本文档.txt".to_string(),
            kind: NewItemKind::EmptyFile {
                ext: ".txt".to_string(),
            },
        },
        NewItemTemplate {
            label: "Markdown 文档 (.md)".to_string(),
            default_name: "新建笔记.md".to_string(),
            kind: NewItemKind::EmptyFile {
                ext: ".md".to_string(),
            },
        },
    ];

    let probes = [
        (".docx", "Word 文档 (.docx)", "新建 Word 文档.docx"),
        (".xlsx", "Excel 工作表 (.xlsx)", "新建 Excel 工作表.xlsx"),
        (".pptx", "PowerPoint 演示文稿 (.pptx)", "新建 PPT 演示文稿.pptx"),
        (".zip", "ZIP 压缩文件夹 (.zip)", "新建压缩文件.zip"),
        (".wps", "WPS 文字 (.wps)", "新建 WPS 文档.wps"),
        (".et", "WPS 表格 (.et)", "新建 WPS 表格.et"),
        (".dps", "WPS 演示 (.dps)", "新建 WPS 演示.dps"),
    ];

    for (ext, label, default_name) in probes {
        if let Some(kind) = probe_registry_shell_new(ext) {
            list.push(NewItemTemplate {
                label: label.to_string(),
                default_name: default_name.to_string(),
                kind,
            });
        }
    }

    list
}

fn probe_registry_shell_new(ext: &str) -> Option<NewItemKind> {
    let direct = format!("{}\\ShellNew", ext);
    if let Some(k) = read_shell_new_key(&direct, ext) {
        return Some(k);
    }

    unsafe {
        let ext_w = to_wide(ext);
        let mut h_ext_raw = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(ext_w.as_ptr()),
            0,
            KEY_READ,
            &mut h_ext_raw,
        )
        .is_err()
        {
            return None;
        }
        let h_ext = OwnedRegKey(h_ext_raw);

        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            if RegEnumKeyExW(
                h_ext.get(),
                idx,
                PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                PWSTR::null(),
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            let len = (name_len as usize).min(name_buf.len());
            let sub = from_wide_slice(&name_buf[..len]);
            let nested = format!("{}\\{}\\ShellNew", ext, sub);
            if let Some(k) = read_shell_new_key(&nested, ext) {
                return Some(k);
            }
            idx += 1;
        }
        None
    }
}

fn read_shell_new_key(subkey: &str, ext: &str) -> Option<NewItemKind> {
    unsafe {
        let sub_w = to_wide(subkey);
        let mut hkey_raw = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(sub_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey_raw,
        )
        .is_err()
        {
            return None;
        }
        let hkey = OwnedRegKey(hkey_raw);

        if let Some(fname) = read_reg_string(hkey.get(), "FileName") {
            if let Some(valid) = resolve_shell_new_template_path(&fname) {
                return Some(NewItemKind::CopyTemplate {
                    ext: ext.to_string(),
                    template_path: valid,
                });
            }
        }

        if let Some(bytes) = read_reg_binary(hkey.get(), "Data") {
            return Some(NewItemKind::BinaryData {
                ext: ext.to_string(),
                bytes,
            });
        }

        let nf = to_wide("NullFile");
        let mut sz = 0u32;
        if RegQueryValueExW(hkey.get(), PCWSTR(nf.as_ptr()), None, None, None, Some(&mut sz))
            .is_ok()
        {
            return Some(NewItemKind::EmptyFile {
                ext: ext.to_string(),
            });
        }

        None
    }
}

fn resolve_shell_new_template_path(raw: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(raw);
    if direct.is_file() {
        return Some(direct);
    }
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let candidates = [
        PathBuf::from(windir).join("ShellNew").join(raw),
        dirs::data_local_dir()
            .unwrap_or_default()
            .join(r"Microsoft\Windows\ShellNew")
            .join(raw),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

unsafe fn expand_env_string(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    let src = to_wide(raw);
    let needed = ExpandEnvironmentStringsW(PCWSTR(src.as_ptr()), None);
    if needed == 0 || needed > 32768 {
        return raw.to_string();
    }
    let mut dst = vec![0u16; needed as usize];
    let written = ExpandEnvironmentStringsW(PCWSTR(src.as_ptr()), Some(&mut dst));
    if written > 0 && (written as usize) <= dst.len() {
        from_wide_slice(&dst[..written as usize])
    } else {
        raw.to_string()
    }
}

unsafe fn read_reg_string(hkey: HKEY, val_name: &str) -> Option<String> {
    let vn = to_wide(val_name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut sz = 0u32;
    if RegQueryValueExW(
        hkey,
        PCWSTR(vn.as_ptr()),
        None,
        Some(&mut ty),
        None,
        Some(&mut sz),
    )
    .is_err()
        || sz == 0
        || sz > MAX_SHELL_NEW_REG_BYTES
    {
        return None;
    }
    if ty != REG_SZ && ty != REG_EXPAND_SZ {
        return None;
    }
    let mut buf = vec![0u8; sz as usize];
    if RegQueryValueExW(
        hkey,
        PCWSTR(vn.as_ptr()),
        None,
        Some(&mut ty),
        Some(buf.as_mut_ptr()),
        Some(&mut sz),
    )
    .is_err()
    {
        return None;
    }
    buf.truncate((sz as usize).min(buf.len()));
    let u16s: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = from_wide_slice(&u16s);
    if s.is_empty() {
        return None;
    }
    Some(if ty == REG_EXPAND_SZ {
        expand_env_string(&s)
    } else {
        s
    })
}

unsafe fn read_reg_binary(hkey: HKEY, val_name: &str) -> Option<Vec<u8>> {
    let vn = to_wide(val_name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut sz = 0u32;
    if RegQueryValueExW(
        hkey,
        PCWSTR(vn.as_ptr()),
        None,
        Some(&mut ty),
        None,
        Some(&mut sz),
    )
    .is_err()
        || sz == 0
        || sz > MAX_SHELL_NEW_REG_BYTES
    {
        return None;
    }
    if ty != REG_BINARY {
        return None;
    }
    let mut buf = vec![0u8; sz as usize];
    if RegQueryValueExW(
        hkey,
        PCWSTR(vn.as_ptr()),
        None,
        Some(&mut ty),
        Some(buf.as_mut_ptr()),
        Some(&mut sz),
    )
    .is_err()
    {
        return None;
    }
    buf.truncate((sz as usize).min(buf.len()));
    Some(buf)
}

/// 排他式新建空/二进制/复制文件：使用 create_new(true) + 重试，绝不覆盖任何已有文件
pub fn create_exclusive_file(
    target_dir: &Path,
    file_name: &str,
    max_attempts: usize,
    mut write_fn: impl FnMut(&mut fs::File) -> io::Result<()>,
) -> Result<PathBuf, String> {
    let fname = std::ffi::OsStr::new(file_name);
    let stem = Path::new(fname)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let ext = Path::new(fname)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    for i in 0..=max_attempts {
        let dest = if i == 0 {
            target_dir.join(fname)
        } else if ext.is_empty() {
            target_dir.join(format!("{} ({})", stem, i))
        } else {
            target_dir.join(format!("{} ({}).{}", stem, i, ext))
        };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                if let Err(e) = write_fn(&mut f) {
                    drop(f);
                    let _ = fs::remove_file(&dest);
                    return Err(e.to_string());
                }
                return Ok(dest);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(format!(
        "目标目录中「{}」同名文件已达上限（{}），已中止新建以防覆盖已有文件",
        file_name, max_attempts
    ))
}

pub fn create_from_template(
    target_dir: &Path,
    tpl: &NewItemTemplate,
    raw_name: &str,
) -> Result<PathBuf, String> {
    create_from_template_with_limit(target_dir, tpl, raw_name, 10_000)
}

pub fn create_from_template_with_limit(
    target_dir: &Path,
    tpl: &NewItemTemplate,
    raw_name: &str,
    max_attempts: usize,
) -> Result<PathBuf, String> {
    let clean = validate_windows_filename(raw_name).map_err(|e| e.to_string())?;
    if !target_dir.is_dir() {
        return Err(format!(
            "目标文件夹不存在（可能已被重命名、移动或删除）：{}",
            target_dir.display()
        ));
    }

    match &tpl.kind {
        NewItemKind::Folder => {
            for i in 0..=max_attempts {
                let dest = if i == 0 {
                    target_dir.join(&clean)
                } else {
                    target_dir.join(format!("{} ({})", clean, i))
                };
                match fs::create_dir(&dest) {
                    Ok(()) => return Ok(dest),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e.to_string()),
                }
            }
            Err(format!(
                "目标目录中「{}」同名文件夹已达上限（{}），已中止新建",
                clean, max_attempts
            ))
        }
        NewItemKind::EmptyFile { ext } => {
            let final_name = ensure_ext(&clean, ext);
            create_exclusive_file(target_dir, &final_name, max_attempts, |_| Ok(()))
        }
        NewItemKind::CopyTemplate { ext, template_path } => {
            let final_name = ensure_ext(&clean, ext);
            create_exclusive_file(target_dir, &final_name, max_attempts, |dst| {
                let mut src = fs::File::open(template_path)?;
                io::copy(&mut src, dst)?;
                Ok(())
            })
        }
        NewItemKind::BinaryData { ext, bytes } => {
            let final_name = ensure_ext(&clean, ext);
            create_exclusive_file(target_dir, &final_name, max_attempts, |dst| {
                dst.write_all(bytes)
            })
        }
    }
}

fn ensure_ext(name: &str, ext: &str) -> String {
    if name.to_lowercase().ends_with(&ext.to_lowercase()) {
        name.to_string()
    } else {
        format!("{}{}", name, ext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_from_template_never_overwrites_existing_file_when_candidates_exhausted() {
        let dir = std::env::temp_dir().join(format!("rust_desk_tpl_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), b"keep_me").unwrap();
        fs::write(dir.join("notes (1).txt"), b"one").unwrap();
        fs::write(dir.join("notes (2).txt"), b"two").unwrap();

        let tpl = NewItemTemplate {
            label: "文本文档 (.txt)".to_string(),
            default_name: "notes".to_string(),
            kind: NewItemKind::EmptyFile {
                ext: ".txt".to_string(),
            },
        };
        let res = create_from_template_with_limit(&dir, &tpl, "notes", 2);
        assert!(res.is_err());
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"keep_me");

        let ok = create_from_template_with_limit(&dir, &tpl, "notes", 3).unwrap();
        assert_eq!(ok, dir.join("notes (3).txt"));
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"keep_me");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_target_dir_is_not_recreated_on_copy_or_create() {
        let base = std::env::temp_dir().join(format!(
            "rust_desk_missing_dir_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let src = base.join("sample.txt");
        fs::write(&src, b"hello").unwrap();

        let renamed_old_dir = base.join("OldFolderName");
        assert!(!renamed_old_dir.exists());

        let copied = copy_or_move_files_into(
            HWND::default(),
            &[src.to_string_lossy().to_string()],
            &renamed_old_dir,
            false,
        );
        assert!(copied.is_empty());
        assert!(!renamed_old_dir.exists());

        let tpl = NewItemTemplate {
            label: "文本文档 (.txt)".to_string(),
            default_name: "note.txt".to_string(),
            kind: NewItemKind::EmptyFile {
                ext: ".txt".to_string(),
            },
        };
        assert!(create_from_template(&renamed_old_dir, &tpl, "note").is_err());
        assert!(!renamed_old_dir.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn format_quoted_paths_matches_windows11_copy_as_path() {
        assert_eq!(
            format_quoted_paths_for_clipboard(&[r"D:\Projects\ClearDesk\README.md".to_string()]),
            "\"D:\\Projects\\ClearDesk\\README.md\""
        );
        assert_eq!(
            format_quoted_paths_for_clipboard(&[
                r"C:\Users\demo\Desktop\a.txt".to_string(),
                "".to_string(),
                "  C:\\Users\\demo\\Desktop\\b c.pdf\r\n\0".to_string(),
            ]),
            "\"C:\\Users\\demo\\Desktop\\a.txt\"\r\n\"C:\\Users\\demo\\Desktop\\b c.pdf\""
        );
        assert_eq!(format_quoted_paths_for_clipboard(&[]), "");
    }
}
