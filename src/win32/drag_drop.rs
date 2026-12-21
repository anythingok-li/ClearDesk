use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{PCWSTR, HRESULT};
use windows::Win32::Foundation::{
    BOOL, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
    E_NOTIMPL, GlobalFree, HWND, LPARAM, OLE_E_ADVISENOTSUPPORTED, POINT, RECT, S_FALSE, S_OK,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Com::{
    IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, DVASPECT_CONTENT, FORMATETC,
    STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
    DROPEFFECT_MOVE,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, DROPFILES, ILCreateFromPathW, ILFree, IShellItem, SHCreateItemFromParsingName,
    SHCreateShellItemArrayFromIDLists,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetCursorPos, GetWindowLongW, GetWindowRect, IsIconic,
    IsWindowVisible, WindowFromPoint, GA_ROOT, GWL_EXSTYLE, WS_EX_TRANSPARENT,
};

use super::{get_window_class, to_wide};
use crate::win32_raii::catch_ffi;

const CF_HDROP_U16: u16 = 15;

/// 跨目录多选（如用户桌面 + 公共桌面混选）`BHID_DataObject` 失败时的纯 `CF_HDROP` 回退对象
#[windows::core::implement(IDataObject)]
struct HdropDataObject {
    paths: Vec<String>,
}

impl HdropDataObject {
    fn build_hdrop_medium(&self) -> windows::core::Result<STGMEDIUM> {
        let mut wide: Vec<u16> = Vec::new();
        for p in &self.paths {
            wide.extend(p.encode_utf16().filter(|&c| c != 0));
            wide.push(0);
        }
        wide.push(0);
        let header_size = std::mem::size_of::<DROPFILES>();
        let data_bytes = wide.len() * std::mem::size_of::<u16>();
        let total = header_size + data_bytes;
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, total)?;
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err(windows::core::Error::from(DV_E_FORMATETC));
            }
            let df = ptr as *mut DROPFILES;
            (*df).pFiles = header_size as u32;
            (*df).pt = POINT { x: 0, y: 0 };
            (*df).fNC = false.into();
            (*df).fWide = true.into();
            std::ptr::copy_nonoverlapping(
                wide.as_ptr() as *const u8,
                ptr.add(header_size),
                data_bytes,
            );
            let _ = GlobalUnlock(hmem);
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hmem },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            })
        }
    }

    fn is_hdrop_request(fmt: *const FORMATETC) -> bool {
        if fmt.is_null() {
            return false;
        }
        let f = unsafe { &*fmt };
        f.cfFormat == CF_HDROP_U16
            && (f.tymed & (TYMED_HGLOBAL.0 as u32)) != 0
            && (f.dwAspect & DVASPECT_CONTENT.0) != 0
    }
}

impl IDataObject_Impl for HdropDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if HdropDataObject::is_hdrop_request(pformatetcin) {
            self.build_hdrop_medium()
        } else {
            Err(windows::core::Error::from(DV_E_FORMATETC))
        }
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(windows::core::Error::from(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if HdropDataObject::is_hdrop_request(pformatetc) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            unsafe {
                (*pformatetcout).ptd = std::ptr::null_mut();
            }
        }
        S_FALSE
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(windows::core::Error::from(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, _dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        Err(windows::core::Error::from(E_NOTIMPL))
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Option<&windows::Win32::System::Com::IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(windows::core::Error::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(windows::core::Error::from(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[windows::core::implement(IDropSource)]
struct FileDropSource {
    escaped: Arc<AtomicBool>,
}

impl IDropSource_Impl for FileDropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> windows::core::HRESULT {
        if fescapepressed.as_bool() {
            self.escaped.store(true, Ordering::SeqCst);
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> windows::core::HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub struct SystemDragOutcome {
    pub effect: DROPEFFECT,
    pub escaped: bool,
    pub drop_point: POINT,
    pub over_desktop_wallpaper: bool,
}

/// 严格校验目标句柄是否属于真实桌面壁纸层：
/// 仅当顶层根窗口本身是 `Progman` 或 `WorkerW` 时，才认同其自身或子控件（`SHELLDLL_DefView`/`SysListView32`），
/// 彻底避免把任务管理器、Everything、7-Zip 等普通窗口里的 `SysListView32` 误判为桌面壁纸。
fn is_shell_desktop_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return true;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let top = if root.0.is_null() { hwnd } else { root };
    let top_cls = get_window_class(top);
    matches!(top_cls.as_str(), "WorkerW" | "Progman")
}

pub fn is_point_over_desktop_wallpaper_ignoring(pt: POINT, ignore_hwnds: &[HWND]) -> bool {
    unsafe {
        let hwnd = WindowFromPoint(pt);
        if hwnd.0.is_null() {
            return true;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let hit_ignored = ignore_hwnds
            .iter()
            .any(|&ig| !ig.0.is_null() && (ig == hwnd || ig == root));
        if !hit_ignored {
            return is_shell_desktop_window(hwnd);
        }

        struct ZSearch<'a> {
            pt: POINT,
            ignore: &'a [HWND],
            found: Option<HWND>,
        }
        let mut ctx = ZSearch {
            pt,
            ignore: ignore_hwnds,
            found: None,
        };
        unsafe extern "system" fn cb(h: HWND, lparam: LPARAM) -> BOOL {
            catch_ffi(BOOL(1), || {
                let ctx = &mut *(lparam.0 as *mut ZSearch<'_>);
                if ctx.ignore.iter().any(|&ig| !ig.0.is_null() && ig == h) {
                    return BOOL(1);
                }
                if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                    return BOOL(1);
                }
                let mut cloaked: u32 = 0;
                if DwmGetWindowAttribute(
                    h,
                    DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut c_void,
                    std::mem::size_of::<u32>() as u32,
                )
                .is_ok()
                    && cloaked != 0
                {
                    return BOOL(1);
                }
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                if (ex & WS_EX_TRANSPARENT.0) != 0 {
                    return BOOL(1);
                }
                let mut r = RECT::default();
                if GetWindowRect(h, &mut r).is_err() || r.right <= r.left || r.bottom <= r.top {
                    return BOOL(1);
                }
                if ctx.pt.x >= r.left
                    && ctx.pt.x < r.right
                    && ctx.pt.y >= r.top
                    && ctx.pt.y < r.bottom
                {
                    ctx.found = Some(h);
                    return BOOL(0);
                }
                BOOL(1)
            })
        }
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut ZSearch<'_> as isize));
        match ctx.found {
            Some(top_real) => is_shell_desktop_window(top_real),
            None => true,
        }
    }
}

/// 支持单选与多选的原生 OLE 系统拖拽：
/// - 多文件优先走 `SHCreateShellItemArrayFromIDLists`；
/// - 跨目录混选（如用户桌面 + 公共桌面）`BHID_DataObject` 失败时自动回退至纯 `CF_HDROP` 对象；
/// - 落点判定忽略自身浮层/时钟/自由图标，避免压在时钟透明边缘时无法生成自由图标。
pub fn start_system_file_drag_many_ignoring(
    paths: &[String],
    ignore_hwnds: &[HWND],
) -> SystemDragOutcome {
    let mut pt = POINT::default();
    let mut cancelled = || {
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        SystemDragOutcome {
            effect: DROPEFFECT(0),
            escaped: true,
            drop_point: pt,
            over_desktop_wallpaper: false,
        }
    };
    let valid_paths: Vec<String> = paths
        .iter()
        .filter(|s| Path::new(s.as_str()).exists())
        .cloned()
        .collect();
    if valid_paths.is_empty() {
        return cancelled();
    }

    unsafe {
        let shell_obj: Option<IDataObject> = if valid_paths.len() == 1 {
            let wide = to_wide(&valid_paths[0]);
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
                .ok()
                .and_then(|item| item.BindToHandler::<_, IDataObject>(None, &BHID_DataObject).ok())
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
            let mut pidls = PidlGuard(Vec::with_capacity(valid_paths.len()));
            for p in &valid_paths {
                let wide = to_wide(p);
                let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
                if !pidl.is_null() {
                    pidls.0.push(pidl);
                }
            }
            if pidls.0.is_empty() {
                None
            } else {
                let const_pidls: Vec<*const ITEMIDLIST> = pidls
                    .0
                    .iter()
                    .map(|&p| p as *const ITEMIDLIST)
                    .collect();
                SHCreateShellItemArrayFromIDLists(&const_pidls)
                    .ok()
                    .and_then(|arr| arr.BindToHandler::<_, IDataObject>(None, &BHID_DataObject).ok())
            }
        };

        let data_obj: IDataObject = shell_obj.unwrap_or_else(|| {
            HdropDataObject {
                paths: valid_paths.clone(),
            }
            .into()
        });

        let escaped = Arc::new(AtomicBool::new(false));
        let source: IDropSource = FileDropSource {
            escaped: escaped.clone(),
        }
        .into();
        let mut effect = DROPEFFECT(0);
        let _ = DoDragDrop(
            &data_obj,
            &source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            &mut effect,
        );
        let _ = GetCursorPos(&mut pt);
        let over_wall = is_point_over_desktop_wallpaper_ignoring(pt, ignore_hwnds);
        SystemDragOutcome {
            effect,
            escaped: escaped.load(Ordering::SeqCst),
            drop_point: pt,
            over_desktop_wallpaper: over_wall,
        }
    }
}
