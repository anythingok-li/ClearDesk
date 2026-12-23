use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SHGetFileInfoW, SHGetStockIconInfo,
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
    SHGSI_ICON, SHGSI_LARGEICON, SHSTOCKICONINFO, SIID_RECYCLER, SIID_RECYCLERFULL,
    SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClassLongPtrW, GetIconInfo, GetWindowThreadProcessId, IsHungAppWindow,
    SendMessageTimeoutW, GCLP_HICON, GCLP_HICONSM, HICON, ICONINFO, ICON_BIG, ICON_SMALL2,
    SMTO_ABORTIFHUNG, WM_GETICON,
};

use crate::d2d::GpuContext;
use crate::util::normalize_path;
use crate::win32::{resolve_aumid_to_installed_exe, resolve_windowsapps_aumid_and_exe, to_wide};
use crate::win32_raii::OwnedHdc;

const MAX_GPU_ICON_ENTRIES: usize = 384;
const MAX_PATH_KEY_CACHE: usize = 1024;
const PATH_KEY_TTL: Duration = Duration::from_secs(30);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);

/// 预乘 BGRA32 图标原始像素（提取后立即上传至共享 GPU 纹理池，不在 CPU 常驻留存）
#[derive(Clone)]
pub struct IconPixels {
    pub width: u32,
    pub height: u32,
    pub premul_bgra: Vec<u8>,
}

struct CachedGpuIcon {
    bitmap: Option<ID2D1Bitmap1>,
    last_used: u64,
    failed_at: Option<Instant>,
}

/// 全局统一 GPU 图标纹理池（全进程共享同一批 `ID2D1Bitmap1`）：
/// - 跨格子 / Dock / 自由图标 / 拖拽幻影 100% 共享纹理，零重复上传
/// - 普通文档按 `SHGFI_SYSICONINDEX` 去重（100 个 PDF 仅存 1 张纹理）
/// - 超大缩略图/图标自动 CPU 区域下采样封顶至 `64 / 96 px`
/// - 内置 LRU 容量上限（384 张）与失败负缓存（60s TTL，防止挂起窗口反复阻塞 UI 线程）
pub struct IconPool {
    entries: HashMap<String, CachedGpuIcon>,
    path_key_cache: HashMap<String, (String, Instant)>,
    ext_sysidx_cache: HashMap<String, Option<i32>>,
    tick: u64,
    icon_px: i32,
}

impl IconPool {
    pub fn new(dpi: f32) -> Self {
        Self {
            entries: HashMap::new(),
            path_key_cache: HashMap::new(),
            ext_sysidx_cache: HashMap::new(),
            tick: 0,
            icon_px: Self::target_px_for_dpi(dpi),
        }
    }

    /// 按屏幕 DPI 动态选择图标像素上限：100%–125% 取 64px，高分屏（150%–200%+）取 96px
    /// （实测 200% DPI 下 128px 相比 96px 多占 ~3.3MB PrivBytes / ~1.8MB PrivWS，而格子图标上限 48 DIP = 96px）
    pub fn target_px_for_dpi(dpi: f32) -> i32 {
        if dpi <= 120.0 {
            64
        } else {
            96
        }
    }

    pub fn icon_px(&self) -> i32 {
        self.icon_px
    }

    /// DPI 档位变化时清空池并按新分辨率按需重建
    pub fn update_dpi(&mut self, dpi: f32) -> bool {
        let next = Self::target_px_for_dpi(dpi);
        if next != self.icon_px {
            self.icon_px = next;
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.path_key_cache.clear();
            return true;
        }
        false
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.path_key_cache.clear();
        self.ext_sysidx_cache.clear();
    }

    /// 目录文件发生增删改后刷新路径元信息快查表（保留已上传的 GPU 纹理复用，仅触发下一次按需校对 mtime）
    pub fn invalidate_path_keys(&mut self) {
        self.path_key_cache.clear();
    }

    pub fn invalidate_path(&mut self, path: &str) {
        let norm = normalize_path(path);
        if let Some((old_key, _)) = self.path_key_cache.remove(&norm) {
            if old_key.starts_with("img:") || old_key.starts_with("custom:") {
                self.entries.remove(&old_key);
            }
        }
    }

    /// 清理不再存活的窗口临时键（防止 Windows 复用 HWND 值命中旧窗口脏图标）
    pub fn retain_active_window_keys(&mut self, active_keys: &HashSet<String>) {
        self.entries
            .retain(|k, _| !k.starts_with("win:") || active_keys.contains(k));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() < MAX_GPU_ICON_ENTRIES {
            return;
        }
        // 淘汰最久未使用的 20%，避免每次插入都全表扫描
        let remove_count = (MAX_GPU_ICON_ENTRIES / 5).max(16);
        let mut keys_by_age: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.last_used, k.clone()))
            .collect();
        keys_by_age.sort_unstable_by_key(|(t, _)| *t);
        for (_, k) in keys_by_age.into_iter().take(remove_count) {
            self.entries.remove(&k);
        }
    }

    fn lookup_key(&mut self, key: &str) -> Option<Option<ID2D1Bitmap1>> {
        let now_tick = self.next_tick();
        if let Some(entry) = self.entries.get_mut(key) {
            if let Some(failed_at) = entry.failed_at {
                if failed_at.elapsed() >= NEGATIVE_CACHE_TTL {
                    self.entries.remove(key);
                    return None;
                }
                entry.last_used = now_tick;
                return Some(None);
            }
            entry.last_used = now_tick;
            return Some(entry.bitmap.clone());
        }
        None
    }

    fn store_key(&mut self, key: String, bitmap: Option<ID2D1Bitmap1>) {
        self.evict_if_needed();
        let now_tick = self.next_tick();
        let failed_at = bitmap.is_none().then(Instant::now);
        self.entries.insert(
            key,
            CachedGpuIcon {
                bitmap,
                last_used: now_tick,
                failed_at,
            },
        );
    }

    fn get_ext_system_icon_index(&mut self, ext: &str) -> Option<i32> {
        if let Some(&cached) = self.ext_sysidx_cache.get(ext) {
            return cached;
        }
        let fake = format!("x.{}", ext);
        let idx = get_system_icon_index_fast(&fake);
        if self.ext_sysidx_cache.len() >= 256 {
            self.ext_sysidx_cache.clear();
        }
        self.ext_sysidx_cache.insert(ext.to_string(), idx);
        idx
    }

    fn resolve_cache_key(&mut self, path: &str, known_meta: Option<(bool, u64, u64)>) -> String {
        if crate::config::is_recycle_bin_target(path) {
            return if crate::win32::query_recycle_bin_item_count() > 0 {
                "sys:recycle:full".to_string()
            } else {
                "sys:recycle:empty".to_string()
            };
        }
        let norm = normalize_path(path);
        if let Some((cached_key, ts)) = self.path_key_cache.get(&norm) {
            if ts.elapsed() < PATH_KEY_TTL {
                return cached_key.clone();
            }
        }

        let p = Path::new(path);
        let key = if norm.starts_with("shell:") {
            format!("custom:{}", norm)
        } else if is_image_file(path) {
            let (mtime, size) = match known_meta {
                Some((_, m, s)) => (m, s),
                None => file_mtime_and_size(p),
            };
            format!("img:{}:{}:{}", norm, mtime, size)
        } else if has_custom_identity_icon_with_dir(path, p, known_meta.map(|(d, _, _)| d)) {
            let mtime = match known_meta {
                Some((_, m, _)) => m,
                None => file_mtime_and_size(p).0,
            };
            format!("custom:{}:{}", norm, mtime)
        } else {
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !ext.is_empty() {
                if let Some(sys_idx) = self.get_ext_system_icon_index(&ext) {
                    format!("sysidx:{}", sys_idx)
                } else {
                    format!("path:{}", norm)
                }
            } else if let Some(sys_idx) = get_system_icon_index_fast(path) {
                format!("sysidx:{}", sys_idx)
            } else {
                format!("path:{}", norm)
            }
        };

        // 同一路径旧版 mtime 纹理立刻清理，防止反复修改图片导致旧版本长期滞留显存
        if let Some((prev_key, _)) = self.path_key_cache.get(&norm) {
            if *prev_key != key
                && (prev_key.starts_with("img:") || prev_key.starts_with("custom:"))
            {
                let old = prev_key.clone();
                self.entries.remove(&old);
            }
        }
        if self.path_key_cache.len() >= MAX_PATH_KEY_CACHE {
            self.path_key_cache.clear();
        }
        self.path_key_cache.insert(norm, (key.clone(), Instant::now()));
        key
    }

    pub fn get_for_path(&mut self, gpu: &GpuContext, path: &str) -> Option<ID2D1Bitmap1> {
        let key = self.resolve_cache_key(path, None);
        if let Some(cached) = self.lookup_key(&key) {
            return cached;
        }
        let bmp = extract_icon_from_path(path, self.icon_px)
            .and_then(|px| upload_bitmap(&gpu.dc, &px));
        self.store_key(key, bmp.clone());
        bmp
    }

    /// 复用调用方已采集的文件元信息，在缓存冷启动时亦零多余 `fs::metadata` 调用
    pub fn get_for_path_with_meta(
        &mut self,
        gpu: &GpuContext,
        path: &str,
        is_dir: bool,
        mtime_secs: u64,
        file_size: u64,
    ) -> Option<ID2D1Bitmap1> {
        let key = self.resolve_cache_key(path, Some((is_dir, mtime_secs, file_size)));
        if let Some(cached) = self.lookup_key(&key) {
            return cached;
        }
        let bmp = extract_icon_from_path(path, self.icon_px)
            .and_then(|px| upload_bitmap(&gpu.dc, &px));
        self.store_key(key, bmp.clone());
        bmp
    }

    pub fn get_for_window(
        &mut self,
        gpu: &GpuContext,
        hwnd: HWND,
        exe_path: Option<&str>,
    ) -> Option<ID2D1Bitmap1> {
        self.get_for_window_keyed(gpu, hwnd, exe_path, None)
    }

    pub fn get_for_window_keyed(
        &mut self,
        gpu: &GpuContext,
        hwnd: HWND,
        exe_path: Option<&str>,
        stable_identity: Option<&str>,
    ) -> Option<ID2D1Bitmap1> {
        if let Some(p) = exe_path {
            let lower = normalize_path(p);
            // UWP 宿主 ApplicationFrameHost.exe 自身图标是通用齿轮，优先从窗口取真实图标
            if !lower.ends_with("applicationframehost.exe") {
                if let Some(bmp) = self.get_for_path(gpu, p) {
                    return Some(bmp);
                }
            }
        }
        let key = if let Some(id) = stable_identity {
            format!("win:id:{}", id)
        } else {
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            format!("win:{}:{:x}", pid, hwnd.0 as usize)
        };
        if let Some(cached) = self.lookup_key(&key) {
            return cached;
        }
        let size = self.icon_px;
        let bmp = extract_icon_from_hwnd(hwnd)
            .or_else(|| exe_path.and_then(|p| extract_icon_from_path(p, size)))
            .map(|px| downsample_if_needed(px, size as u32))
            .and_then(|px| upload_bitmap(&gpu.dc, &px));
        self.store_key(key, bmp.clone());
        bmp
    }
}

fn file_mtime_and_size(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t: SystemTime| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (mtime, meta.len())
}

/// 可执行文件/快捷方式/文件夹/自定义图标文件需要按路径独立缓存，其余普通文档按系统图标索引共享
fn has_custom_identity_icon_with_dir(path: &str, p: &Path, known_is_dir: Option<bool>) -> bool {
    if known_is_dir.unwrap_or_else(|| p.is_dir()) {
        return true;
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if path.to_ascii_lowercase().starts_with("shell:") {
        return true;
    }
    matches!(
        ext.as_str(),
        "exe" | "lnk" | "url" | "ico" | "scr" | "cpl" | "msc" | "appref-ms"
    )
}

/// 零触盘按文件属性与扩展名查询系统图标索引（避免 SHGetFileInfoW 访问磁盘/UNC）
fn get_system_icon_index_fast(path: &str) -> Option<i32> {
    let wide = to_wide(path);
    unsafe {
        let mut info = SHFILEINFOW::default();
        let ret = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
        );
        if ret != 0 && info.iIcon >= 0 {
            Some(info.iIcon)
        } else {
            None
        }
    }
}

pub fn upload_bitmap(dc: &ID2D1DeviceContext, pixels: &IconPixels) -> Option<ID2D1Bitmap1> {
    if pixels.width == 0
        || pixels.height == 0
        || pixels.premul_bgra.len() != (pixels.width * pixels.height * 4) as usize
    {
        return None;
    }
    unsafe {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let pitch = pixels.width * 4;
        dc.CreateBitmap(
            D2D_SIZE_U {
                width: pixels.width,
                height: pixels.height,
            },
            Some(pixels.premul_bgra.as_ptr() as *const c_void),
            pitch,
            &props,
        )
        .ok()
    }
}

/// 判断是否为常见图片文件（优先直接显示 Windows 原生图片缩略图；`.ico` 走图标管线以保留留白）
fn is_image_file(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "avif" | "heic"
    )
}

/// 超出目标分辨率时执行高质量 CPU 区域平均降采样（彻底杜绝 256/512/1024px 原图撑爆显存）
fn downsample_if_needed(px: IconPixels, max_side: u32) -> IconPixels {
    let max_side = max_side.max(16);
    if px.width <= max_side && px.height <= max_side {
        return px;
    }
    if px.width == 0
        || px.height == 0
        || px.premul_bgra.len() != (px.width * px.height * 4) as usize
    {
        return px;
    }
    let scale = (max_side as f32) / (px.width.max(px.height) as f32);
    let dst_w = ((px.width as f32) * scale).round().max(1.0) as u32;
    let dst_h = ((px.height as f32) * scale).round().max(1.0) as u32;
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];

    let sx_ratio = px.width as f32 / dst_w as f32;
    let sy_ratio = px.height as f32 / dst_h as f32;

    for dy in 0..dst_h {
        let y0 = (dy as f32 * sy_ratio).floor() as u32;
        let y1 = (((dy + 1) as f32 * sy_ratio).ceil() as u32).clamp(y0 + 1, px.height);
        for dx in 0..dst_w {
            let x0 = (dx as f32 * sx_ratio).floor() as u32;
            let x1 = (((dx + 1) as f32 * sx_ratio).ceil() as u32).clamp(x0 + 1, px.width);

            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            let mut sa = 0u32;
            let mut cnt = 0u32;
            for sy in y0..y1 {
                let row = (sy * px.width * 4) as usize;
                for sx in x0..x1 {
                    let i = row + (sx * 4) as usize;
                    sb += px.premul_bgra[i] as u32;
                    sg += px.premul_bgra[i + 1] as u32;
                    sr += px.premul_bgra[i + 2] as u32;
                    sa += px.premul_bgra[i + 3] as u32;
                    cnt += 1;
                }
            }
            let di = ((dy * dst_w + dx) * 4) as usize;
            let half = cnt / 2;
            out[di] = ((sb + half) / cnt) as u8;
            out[di + 1] = ((sg + half) / cnt) as u8;
            out[di + 2] = ((sr + half) / cnt) as u8;
            out[di + 3] = ((sa + half) / cnt) as u8;
        }
    }

    IconPixels {
        width: dst_w,
        height: dst_h,
        premul_bgra: out,
    }
}

/// 规范化图标/缩略图包围盒：
/// 1. 裁剪 Windows 注入的大片透明留白并居中；
/// 2. 保护本身占比 >= 78% 且居中的现代图标；
/// 3. 将非正方形图片缩略图等比居中放入正方形透明画布，避免绘制变形。
fn normalize_icon_pixels(px: IconPixels, is_thumbnail: bool) -> IconPixels {
    let w = px.width;
    let h = px.height;
    if w < 4 || h < 4 || px.premul_bgra.len() != (w * h * 4) as usize {
        return px;
    }

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;

    for y in 0..h {
        let row = (y * w * 4) as usize;
        for x in 0..w {
            let a = px.premul_bgra[row + (x * 4) as usize + 3];
            if a > 16 {
                found = true;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }

    if !found {
        return px;
    }

    let cw = max_x - min_x + 1;
    let ch = max_y - min_y + 1;
    let content_side = cw.max(ch);
    let min_dim = w.min(h);

    let left_gap = min_x;
    let right_gap = w - 1 - max_x;
    let top_gap = min_y;
    let bottom_gap = h - 1 - max_y;

    let off_center = left_gap.abs_diff(right_gap) > (w / 6).max(3)
        || top_gap.abs_diff(bottom_gap) > (h / 6).max(3);
    let too_small = content_side * 100 < min_dim * 78;
    let non_square = w != h;

    if !is_thumbnail && !off_center && !too_small && !non_square {
        return px;
    }

    let out_side = if is_thumbnail {
        content_side.max(1)
    } else {
        ((content_side as f32) / 0.88).ceil() as u32
    }
    .max(content_side);

    let mut out = vec![0u8; (out_side * out_side * 4) as usize];
    let dst_x0 = (out_side - cw) / 2;
    let dst_y0 = (out_side - ch) / 2;

    for row_i in 0..ch {
        let src_start = (((min_y + row_i) * w + min_x) * 4) as usize;
        let dst_start = (((dst_y0 + row_i) * out_side + dst_x0) * 4) as usize;
        let len = (cw * 4) as usize;
        out[dst_start..dst_start + len]
            .copy_from_slice(&px.premul_bgra[src_start..src_start + len]);
    }

    IconPixels {
        width: out_side,
        height: out_side,
        premul_bgra: out,
    }
}

fn extract_icon_from_path_inner(path: &str, size: i32) -> Option<IconPixels> {
    let wide = to_wide(path);
    let is_img = is_image_file(path);
    let is_shell_apps = path
        .trim()
        .to_ascii_lowercase()
        .starts_with("shell:appsfolder\\");
    let max_side = size.max(16) as u32;
    unsafe {
        if let Ok(factory) =
            SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide.as_ptr()), None)
        {
            if is_img {
                if let Ok(hbm) = factory.GetImage(
                    SIZE { cx: size, cy: size },
                    SIIGBF_BIGGERSIZEOK | SIIGBF_RESIZETOFIT,
                ) {
                    let px = hbitmap_to_pixels(hbm, None);
                    let _ = DeleteObject(hbm);
                    if let Some(p) = px {
                        let norm = normalize_icon_pixels(p, true);
                        return Some(downsample_if_needed(norm, max_side));
                    }
                }
            }

            if let Ok(hbm) = factory.GetImage(
                SIZE { cx: size, cy: size },
                SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
            ) {
                let px = hbitmap_to_pixels(hbm, None);
                let _ = DeleteObject(hbm);
                if let Some(p) = px {
                    let norm = normalize_icon_pixels(p, false);
                    return Some(downsample_if_needed(norm, max_side));
                }
            }

            // 部分 MSIX/UWP AppsFolder 项仅支持默认 Tile 位图（不返回 SIIGBF_ICONONLY）
            if is_shell_apps {
                if let Ok(hbm) = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_BIGGERSIZEOK)
                {
                    let px = hbitmap_to_pixels(hbm, None);
                    let _ = DeleteObject(hbm);
                    if let Some(p) = px {
                        let norm = normalize_icon_pixels(p, false);
                        return Some(downsample_if_needed(norm, max_side));
                    }
                }
            }
        }

        if is_shell_apps {
            return None;
        }

        let mut info = SHFILEINFOW::default();
        let ret = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if ret != 0 && !info.hIcon.0.is_null() {
            let px = hicon_to_pixels(info.hIcon);
            let _ = DestroyIcon(info.hIcon);
            return px.map(|p| downsample_if_needed(normalize_icon_pixels(p, false), max_side));
        }
    }
    None
}

fn extract_recycle_bin_icon(size: i32, full: bool) -> Option<IconPixels> {
    let max_side = size.max(48) as u32;
    let mut sii = SHSTOCKICONINFO {
        cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
        ..Default::default()
    };
    let siid = if full { SIID_RECYCLERFULL } else { SIID_RECYCLER };
    unsafe {
        if SHGetStockIconInfo(siid, SHGSI_ICON | SHGSI_LARGEICON, &mut sii).is_ok()
            && !sii.hIcon.0.is_null()
        {
            let px = hicon_to_pixels(sii.hIcon);
            let _ = DestroyIcon(sii.hIcon);
            return px.map(|p| downsample_if_needed(normalize_icon_pixels(p, false), max_side));
        }
    }
    None
}

fn extract_icon_from_path(path: &str, size: i32) -> Option<IconPixels> {
    if crate::config::is_recycle_bin_target(path) {
        if let Some(px) = extract_icon_from_path_inner(path, size) {
            return Some(px);
        }
        let full = crate::win32::query_recycle_bin_item_count() > 0;
        return extract_recycle_bin_icon(size, full);
    }
    let trimmed = path.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(aumid) = lower
        .strip_prefix("shell:appsfolder\\")
        .map(|_| trimmed["shell:AppsFolder\\".len()..].trim())
        .filter(|a| !a.is_empty())
    {
        // 对 MSIX/Store 应用：优先从已安装最新版本 exe 提取透明高清图标（避免 UWP Tile 色块背景），
        // 若无独立 exe 资源（纯 UWP 如计算器/设置）则回退至 shell:AppsFolder 原生图标。
        if let Some(installed_exe) = resolve_aumid_to_installed_exe(aumid) {
            if let Some(px) = extract_icon_from_path_inner(&installed_exe, size) {
                return Some(px);
            }
        }
        return extract_icon_from_path_inner(trimmed, size);
    }

    if !Path::new(trimmed).exists() {
        // 兜底自愈：旧配置中残留的失效 WindowsApps 旧版本路径自动转向当前已安装最新版本
        if let Some((aumid, latest_exe)) = resolve_windowsapps_aumid_and_exe(trimmed) {
            if let Some(exe) = latest_exe {
                if let Some(px) = extract_icon_from_path_inner(&exe, size) {
                    return Some(px);
                }
            }
            let apps_uri = format!("shell:AppsFolder\\{}", aumid);
            if let Some(px) = extract_icon_from_path_inner(&apps_uri, size) {
                return Some(px);
            }
        }
    }

    extract_icon_from_path_inner(trimmed, size)
}

fn extract_icon_from_hwnd(hwnd: HWND) -> Option<IconPixels> {
    unsafe {
        let mut hicon = HICON::default();
        if !IsHungAppWindow(hwnd).as_bool() {
            for kind in [ICON_BIG as usize, ICON_SMALL2 as usize] {
                let mut res: usize = 0;
                let ok = SendMessageTimeoutW(
                    hwnd,
                    WM_GETICON,
                    WPARAM(kind),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    40,
                    Some(&mut res),
                );
                if ok.0 != 0 && res != 0 {
                    hicon = HICON(res as *mut c_void);
                    break;
                }
            }
        }
        if hicon.0.is_null() {
            let ptr = GetClassLongPtrW(hwnd, GCLP_HICON);
            if ptr != 0 {
                hicon = HICON(ptr as *mut c_void);
            }
        }
        if hicon.0.is_null() {
            let ptr = GetClassLongPtrW(hwnd, GCLP_HICONSM);
            if ptr != 0 {
                hicon = HICON(ptr as *mut c_void);
            }
        }
        if !hicon.0.is_null() {
            return hicon_to_pixels(hicon).map(|p| normalize_icon_pixels(p, false));
        }
    }
    None
}

fn hicon_to_pixels(hicon: HICON) -> Option<IconPixels> {
    unsafe {
        let mut ii = ICONINFO::default();
        if GetIconInfo(hicon, &mut ii).is_err() {
            return None;
        }
        let res = if !ii.hbmColor.0.is_null() {
            hbitmap_to_pixels(ii.hbmColor, Some(ii.hbmMask))
        } else {
            None
        };
        if !ii.hbmColor.0.is_null() {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.0.is_null() {
            let _ = DeleteObject(ii.hbmMask);
        }
        res
    }
}

fn hbitmap_to_pixels(hbm: HBITMAP, mask: Option<HBITMAP>) -> Option<IconPixels> {
    unsafe {
        let mut bm = BITMAP::default();
        if GetObjectW(
            hbm,
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut c_void),
        ) == 0
        {
            return None;
        }
        let w = bm.bmWidth;
        let h = bm.bmHeight.abs();
        if w <= 0 || h <= 0 || w > 2048 || h > 2048 {
            return None;
        }

        let hdc_raw = CreateCompatibleDC(None);
        if hdc_raw.0.is_null() {
            return None;
        }
        let hdc = OwnedHdc(hdc_raw);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        // 遵循 MSDN GetDIBits 规范：调用 GetDIBits 时绝不将目标 HBITMAP 选入 DC
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc.get(),
            hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        if lines == 0 {
            return None;
        }

        // 检查是否完全没有非零 Alpha（老旧 24bpp 图标需靠 mask 补 Alpha）
        let has_alpha = buf.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
        if !has_alpha {
            let mut applied_mask = false;
            if let Some(hmask) = mask {
                if !hmask.0.is_null() {
                    let mut mbuf = vec![0u8; (w * h * 4) as usize];
                    let mlines = GetDIBits(
                        hdc.get(),
                        hmask,
                        0,
                        h as u32,
                        Some(mbuf.as_mut_ptr() as *mut c_void),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    );
                    if mlines > 0 {
                        for (px, mpx) in buf
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(mbuf.as_chunks::<4>().0.iter())
                        {
                            px[3] = if mpx[0] == 0 { 255 } else { 0 };
                        }
                        applied_mask = true;
                    }
                }
            }
            if !applied_mask {
                for px in buf.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }

        // 检测是否已是 Premultiplied Alpha（IShellItemImageFactory 常直接返回 PARGB），避免半透明边缘二次预乘发黑
        let already_premul = if has_alpha && mask.is_none() {
            let mut has_semi = false;
            let mut exceeds = false;
            for px in buf.as_chunks::<4>().0 {
                let a = px[3];
                if a > 0 && a < 255 {
                    has_semi = true;
                }
                if px[0] > a || px[1] > a || px[2] > a {
                    exceeds = true;
                    break;
                }
            }
            has_semi && !exceeds
        } else {
            false
        };

        if !already_premul {
            for px in buf.as_chunks_mut::<4>().0 {
                let a = px[3] as u16;
                px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
                px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
                px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
            }
        }

        Some(IconPixels {
            width: w as u32,
            height: h as u32,
            premul_bgra: buf,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_canvas(w: u32, h: u32, rx: std::ops::Range<u32>, ry: std::ops::Range<u32>) -> IconPixels {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in ry {
            for x in rx.clone() {
                let i = ((y * w + x) * 4) as usize;
                buf[i] = 200;
                buf[i + 1] = 150;
                buf[i + 2] = 100;
                buf[i + 3] = 255;
            }
        }
        IconPixels {
            width: w,
            height: h,
            premul_bgra: buf,
        }
    }

    #[test]
    fn small_top_left_padded_icon_is_cropped_and_centered() {
        let raw = mk_canvas(96, 96, 0..32, 0..32);
        let norm = normalize_icon_pixels(raw, false);
        assert_eq!(norm.width, norm.height);
        assert!(norm.width <= 40 && norm.width >= 34);
    }

    #[test]
    fn normal_modern_icon_keeps_original_canvas() {
        let raw = mk_canvas(96, 96, 6..90, 6..90);
        let norm = normalize_icon_pixels(raw, false);
        assert_eq!(norm.width, 96);
        assert_eq!(norm.height, 96);
    }

    #[test]
    fn wide_image_thumbnail_is_centered_into_square_without_distortion() {
        let raw = mk_canvas(96, 54, 0..96, 0..54);
        let norm = normalize_icon_pixels(raw, true);
        assert_eq!(norm.width, 96);
        assert_eq!(norm.height, 96);
        assert_eq!(norm.premul_bgra[3], 0);
        let mid_idx = ((48 * 96 + 48) * 4 + 3) as usize;
        assert_eq!(norm.premul_bgra[mid_idx], 255);
    }

    #[test]
    fn oversized_thumbnail_is_downsampled_to_cap() {
        let big = mk_canvas(512, 256, 0..512, 0..256);
        let small = downsample_if_needed(big, 96);
        assert_eq!(small.width, 96);
        assert_eq!(small.height, 48);
        assert_eq!(small.premul_bgra[3], 255);
    }

    #[test]
    fn dpi_target_tier_scales_for_4k_displays() {
        assert_eq!(IconPool::target_px_for_dpi(96.0), 64);
        assert_eq!(IconPool::target_px_for_dpi(120.0), 64);
        assert_eq!(IconPool::target_px_for_dpi(144.0), 96);
        assert_eq!(IconPool::target_px_for_dpi(192.0), 96);
    }

    #[test]
    fn icon_pool_lru_respects_max_capacity() {
        let mut pool = IconPool::new(96.0);
        for i in 0..(MAX_GPU_ICON_ENTRIES + 50) {
            pool.store_key(format!("k:{}", i), None);
        }
        assert!(pool.len() <= MAX_GPU_ICON_ENTRIES);
    }

    #[test]
    fn shell_appsfolder_icon_extracts_installed_store_app() {
        let _com = crate::win32_raii::ComStaGuard::init();
        let old_wt = r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.25.3131.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe";
        if let Some((aumid, latest_exe)) = resolve_windowsapps_aumid_and_exe(old_wt) {
            assert_eq!(aumid, "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App");
            let uri = format!("shell:AppsFolder\\{}", aumid);
            let px = extract_icon_from_path(&uri, 96)
                .expect("已安装的 Windows Terminal 必须能提取出有效图标像素");
            let opaque_pixels = px
                .premul_bgra
                .chunks_exact(4)
                .filter(|c| c[3] > 16)
                .count();
            assert!(
                opaque_pixels > 32,
                "提取的图标不应为全透明 (latest_exe={latest_exe:?}, size={}x{})",
                px.width,
                px.height
            );
        }
    }
}
