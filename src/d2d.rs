use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;

use windows::core::{Interface, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
    D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1,
    ID2D1LinearGradientBrush, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM, D2D1_DASH_STYLE_SOLID,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_INTERPOLATION_MODE_LINEAR,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_LINE_JOIN_ROUND, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_FEATURE_LEVEL_9_1, D3D_FEATURE_LEVEL_9_3,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat,
    IDWriteTextLayout, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE,
    DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_LINE_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::app_msg::WM_APP_GPU_RECOVER;
use crate::win32::to_wide;

/// Direct2D 设备丢失错误码（用于标记表面恢复）
const D2DERR_RECREATE_TARGET_HR: i32 = 0x8899000Cu32 as i32;
const DXGI_ERROR_DEVICE_REMOVED_HR: i32 = 0x887A0005u32 as i32;
const DXGI_ERROR_DEVICE_RESET_HR: i32 = 0x887A0007u32 as i32;

/// 紧凑 RGBA 颜色值类型，消除绘图原语 4 参数散传
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const WHITE: Self = Self::new(1.0, 1.0, 1.0, 1.0);
    pub const TRANSPARENT: Self = Self::new(0.0, 0.0, 0.0, 0.0);

    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub const fn white(a: f32) -> Self {
        Self::new(1.0, 1.0, 1.0, a)
    }

    pub const fn black(a: f32) -> Self {
        Self::new(0.0, 0.0, 0.0, a)
    }

    pub const fn rgb(rgb: (f32, f32, f32), a: f32) -> Self {
        Self::new(rgb.0, rgb.1, rgb.2, a)
    }

    #[inline]
    fn to_d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

/// 全进程共享的 GPU 渲染引擎：
/// - 全局唯一 `ID2D1DeviceContext`（取代原先 23+ 个每窗口独立上下文）
/// - 全局唯一可 `SetColor()` 复用的 `ID2D1SolidColorBrush`（每帧 0 次 COM 画刷分配）
/// - 共享圆帽/虚线 `ID2D1StrokeStyle` 与线性渐变画刷缓存（每帧 0 次渐变 COM 分配）
pub struct GpuContext {
    pub d3d_device: ID3D11Device,
    dxgi_device3: Option<IDXGIDevice3>,
    pub dxgi_factory: IDXGIFactory2,
    pub d2d_factory: ID2D1Factory1,
    pub d2d_device: ID2D1Device,
    pub dcomp_device: IDCompositionDevice,
    pub dwrite_factory: IDWriteFactory,
    pub dc: ID2D1DeviceContext,
    solid_brush: ID2D1SolidColorBrush,
    round_stroke: Option<ID2D1StrokeStyle>,
    dash_stroke: Option<ID2D1StrokeStyle>,
    gradient_cache: RefCell<HashMap<u64, ID2D1LinearGradientBrush>>,
    font_exists_cache: RefCell<HashMap<String, bool>>,
    notify_hwnd: Cell<isize>,
    device_lost: Cell<bool>,
}

impl GpuContext {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
                D3D_FEATURE_LEVEL_9_3,
                D3D_FEATURE_LEVEL_9_1,
            ];
            let mut d3d_device: Option<ID3D11Device> = None;
            let hr = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                None,
            );
            if hr.is_err() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    None,
                )
                .map_err(|e| format!("D3D11CreateDevice 失败: {:?}", e))?;
            }
            let d3d_device = d3d_device.ok_or("未获取到 D3D11Device")?;
            let dxgi_device: IDXGIDevice = d3d_device
                .cast()
                .map_err(|e| format!("cast IDXGIDevice 失败: {:?}", e))?;
            let dxgi_device3 = dxgi_device.cast::<IDXGIDevice3>().ok();
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter 失败: {:?}", e))?;
            let dxgi_factory: IDXGIFactory2 = adapter
                .GetParent()
                .map_err(|e| format!("GetParent IDXGIFactory2 失败: {:?}", e))?;

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory 失败: {:?}", e))?;
            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_device)
                .map_err(|e| format!("D2D CreateDevice 失败: {:?}", e))?;

            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice 失败: {:?}", e))?;

            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory 失败: {:?}", e))?;

            let dc = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .map_err(|e| format!("CreateDeviceContext 失败: {:?}", e))?;
            dc.SetDpi(96.0, 96.0);

            let solid_brush = dc
                .CreateSolidColorBrush(&Rgba::WHITE.to_d2d(), None)
                .map_err(|e| format!("CreateSolidColorBrush 失败: {:?}", e))?;

            let round_props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 4.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            let round_stroke =
                ID2D1Factory::CreateStrokeStyle(&d2d_factory, &round_props, None).ok();

            let dash_props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 4.0,
                dashStyle: D2D1_DASH_STYLE_CUSTOM,
                dashOffset: 0.0,
            };
            let dash_pattern = [4.0f32, 3.0f32];
            let dash_stroke = ID2D1Factory::CreateStrokeStyle(
                &d2d_factory,
                &dash_props,
                Some(&dash_pattern),
            )
            .ok();

            Ok(Self {
                d3d_device,
                dxgi_device3,
                dxgi_factory,
                d2d_factory,
                d2d_device,
                dcomp_device,
                dwrite_factory,
                dc,
                solid_brush,
                round_stroke,
                dash_stroke,
                gradient_cache: RefCell::new(HashMap::new()),
                font_exists_cache: RefCell::new(HashMap::new()),
                notify_hwnd: Cell::new(0),
                device_lost: Cell::new(false),
            })
        }
    }

    pub fn set_notify_hwnd(&self, hwnd: HWND) {
        self.notify_hwnd.set(hwnd.0 as isize);
    }

    pub fn is_device_lost(&self) -> bool {
        self.device_lost.get()
    }

    pub fn mark_device_lost(&self) {
        let was_lost = self.device_lost.replace(true);
        if !was_lost {
            let raw = self.notify_hwnd.get();
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        HWND(raw as *mut c_void),
                        WM_APP_GPU_RECOVER,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }

    /// 主动探活 D3D11 与 DirectComposition 设备状态（睡眠唤醒/解锁/显示变更时调用）
    pub fn check_device_health(&self) -> bool {
        if self.device_lost.get() {
            return false;
        }
        unsafe {
            if self.d3d_device.GetDeviceRemovedReason().is_err() {
                self.mark_device_lost();
                return false;
            }
            if let Ok(valid) = self.dcomp_device.CheckDeviceState() {
                if !valid.as_bool() {
                    self.mark_device_lost();
                    return false;
                }
            }
        }
        true
    }

    fn record_hr(&self, hr: windows::core::HRESULT) {
        if matches!(
            hr.0,
            D2DERR_RECREATE_TARGET_HR | DXGI_ERROR_DEVICE_REMOVED_HR | DXGI_ERROR_DEVICE_RESET_HR
        ) {
            self.mark_device_lost();
        }
    }

    /// 真实探测系统是否已安装指定字体家族（规避 DirectWrite `CreateTextFormat` 不校验字体存在性）
    pub fn has_font_family(&self, family: &str) -> bool {
        if let Some(&cached) = self.font_exists_cache.borrow().get(family) {
            return cached;
        }
        let exists = unsafe {
            let mut collection: Option<IDWriteFontCollection> = None;
            if self
                .dwrite_factory
                .GetSystemFontCollection(&mut collection, false)
                .is_ok()
            {
                if let Some(col) = collection {
                    let wide = to_wide(family);
                    let mut idx = 0u32;
                    let mut found = BOOL(0);
                    col.FindFamilyName(PCWSTR(wide.as_ptr()), &mut idx, &mut found)
                        .is_ok()
                        && found.as_bool()
                } else {
                    false
                }
            } else {
                false
            }
        };
        self.font_exists_cache
            .borrow_mut()
            .insert(family.to_string(), exists);
        exists
    }

    /// 按候选列表依次探测系统中实际存在的字体，全缺失时回退至 `fallback`
    pub fn resolve_font_family<'a>(&self, candidates: &[&'a str], fallback: &'a str) -> &'a str {
        for &c in candidates {
            if self.has_font_family(c) {
                return c;
            }
        }
        fallback
    }

    #[inline]
    fn gradient_cache_key(top: Rgba, bottom: Rgba) -> u64 {
        let pack = |c: Rgba| -> u32 {
            let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u32;
            let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u32;
            let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u32;
            let a = (c.a.clamp(0.0, 1.0) * 255.0).round() as u32;
            (r << 24) | (g << 16) | (b << 8) | a
        };
        ((pack(top) as u64) << 32) | (pack(bottom) as u64)
    }

    fn get_or_create_linear_gradient(
        &self,
        top: Rgba,
        bottom: Rgba,
        start: D2D_POINT_2F,
        end: D2D_POINT_2F,
    ) -> Option<ID2D1LinearGradientBrush> {
        let key = Self::gradient_cache_key(top, bottom);
        if let Some(existing) = self.gradient_cache.borrow().get(&key).cloned() {
            unsafe {
                existing.SetStartPoint(start);
                existing.SetEndPoint(end);
            }
            return Some(existing);
        }
        unsafe {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: top.to_d2d(),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: bottom.to_d2d(),
                },
            ];
            let coll = ID2D1RenderTarget::CreateGradientStopCollection(
                &self.dc,
                &stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            )
            .ok()?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: start,
                endPoint: end,
            };
            let brush = self.dc.CreateLinearGradientBrush(&props, None, &coll).ok()?;
            let mut map = self.gradient_cache.borrow_mut();
            if map.len() >= 32 {
                map.clear();
            }
            map.insert(key, brush.clone());
            Some(brush)
        }
    }

    #[inline]
    fn set_color(&self, color: Rgba) -> &ID2D1SolidColorBrush {
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
        }
        &self.solid_brush
    }

    /// 空闲时通知显卡驱动释放暂存显存
    pub fn trim(&self) {
        unsafe {
            if let Some(dev3) = &self.dxgi_device3 {
                dev3.Trim();
            }
        }
    }

    /// 显式提交 DirectComposition 合成树变更（确保已释放 Surface/Visual 立即回收）
    pub fn commit_dcomp(&self) {
        unsafe {
            let _ = self.dcomp_device.Commit();
        }
    }

    pub fn create_text_format(
        &self,
        size_px: f32,
        bold: bool,
        center_h: bool,
        center_v: bool,
        wrap: bool,
    ) -> Result<IDWriteTextFormat, String> {
        let weight = if bold {
            DWRITE_FONT_WEIGHT_SEMI_BOLD.0 as u32
        } else {
            DWRITE_FONT_WEIGHT_NORMAL.0 as u32
        };
        let align_h = if center_h { 1 } else { 0 };
        let family = self.resolve_font_family(
            &["Segoe UI Variable Text", "Microsoft YaHei UI"],
            "Microsoft YaHei UI",
        );
        self.create_text_format_full(family, size_px, weight, align_h, center_v, wrap, true)
    }

    /// align_h: 0 = left, 1 = center, 2 = right
    pub fn create_text_format_aligned(
        &self,
        size_px: f32,
        bold: bool,
        align_h: u8,
        center_v: bool,
        wrap: bool,
    ) -> Result<IDWriteTextFormat, String> {
        let weight = if bold {
            DWRITE_FONT_WEIGHT_SEMI_BOLD.0 as u32
        } else {
            DWRITE_FONT_WEIGHT_NORMAL.0 as u32
        };
        let family = self.resolve_font_family(
            &["Segoe UI Variable Text", "Microsoft YaHei UI"],
            "Microsoft YaHei UI",
        );
        self.create_text_format_full(family, size_px, weight, align_h, center_v, wrap, true)
    }

    pub fn create_custom_text_format(
        &self,
        font_family: &str,
        size_px: f32,
        weight: u32,
        align_h: u8,
        center_v: bool,
        ellipsis: bool,
    ) -> Result<IDWriteTextFormat, String> {
        self.create_text_format_full(font_family, size_px, weight, align_h, center_v, false, ellipsis)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_text_format_full(
        &self,
        font_family: &str,
        size_px: f32,
        weight: u32,
        align_h: u8,
        center_v: bool,
        wrap: bool,
        ellipsis: bool,
    ) -> Result<IDWriteTextFormat, String> {
        unsafe {
            let font_name = to_wide(font_family);
            let locale = to_wide("zh-CN");
            let sz = size_px.max(8.0);
            let fmt = self
                .dwrite_factory
                .CreateTextFormat(
                    PCWSTR(font_name.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT(weight as i32),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    sz,
                    PCWSTR(locale.as_ptr()),
                )
                .map_err(|e| format!("CreateTextFormat({}) 失败: {:?}", font_family, e))?;

            let _ = fmt.SetTextAlignment(match align_h {
                1 => DWRITE_TEXT_ALIGNMENT_CENTER,
                2 => DWRITE_TEXT_ALIGNMENT_TRAILING,
                _ => DWRITE_TEXT_ALIGNMENT_LEADING,
            });
            let _ = fmt.SetParagraphAlignment(if center_v {
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR
            });
            if wrap {
                let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK);
                // 使用 UNIFORM 模式使自定义行距真实生效，避免默认行距撑破 2 行文字区
                let _ = fmt.SetLineSpacing(
                    DWRITE_LINE_SPACING_METHOD_UNIFORM,
                    sz * 1.20,
                    sz * 0.94,
                );
            } else {
                let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            }

            if ellipsis {
                if let Ok(sign) = self.dwrite_factory.CreateEllipsisTrimmingSign(&fmt) {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = fmt.SetTrimming(&trimming, &sign);
                }
            }
            Ok(fmt)
        }
    }

    pub fn measure_text_width(&self, text: &str, fmt: &IDWriteTextFormat, max_w: f32) -> f32 {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return 0.0;
        }
        unsafe {
            if let Ok(layout) = self
                .dwrite_factory
                .CreateTextLayout(&wide, fmt, max_w.max(1.0), 100.0)
            {
                let mut metrics = Default::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    return metrics.widthIncludingTrailingWhitespace;
                }
            }
        }
        0.0
    }
}

/// 窗口合成表面（全进程共享 `GpuContext.dc` 与 `GpuContext.solid_brush`）。
///
/// 全窗口统一使用 Flip-Model `IDXGISwapChain1` + 共享 `ID2D1DeviceContext`：
/// 实测在 Windows 11 + AMD 驱动（amdxx64.dll）上，`IDCompositionSurface` 每次重绘
/// 调用 `CreateBitmapFromDxgiSurface` 会在写合并显存/私有工作集中持续留存且 `DXGI::Trim()`
/// 无法回收（200 次重绘增长 +8.3MB PrivWS）；而共享 DC 交换链 50 次重绘 0MB 增长，
/// 且相比旧版多 DC 方案仍节省 ~12MB PrivWS。
pub struct WindowSurface {
    dcomp_device: IDCompositionDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
    swap_chain: IDXGISwapChain1,
    target_bitmap: Option<ID2D1Bitmap1>,
    skip_drop_commit: bool,
    pub width: u32,
    pub height: u32,
}

impl WindowSurface {
    /// 创建共享 `GpuContext.dc` 的 Flip-Model 双缓冲交换链表面
    pub fn new_swap_chain(
        gpu: &GpuContext,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let w = width.max(2);
        let h = height.max(2);
        unsafe {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };

            let swap_chain = gpu
                .dxgi_factory
                .CreateSwapChainForComposition(&gpu.d3d_device, &desc, None)
                .map_err(|e| {
                    gpu.record_hr(e.code());
                    format!("CreateSwapChainForComposition 失败: {:?}", e)
                })?;

            let target = gpu
                .dcomp_device
                .CreateTargetForHwnd(hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd 失败: {:?}", e))?;
            let visual = gpu
                .dcomp_device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual 失败: {:?}", e))?;
            visual
                .SetContent(&swap_chain)
                .map_err(|e| format!("Visual::SetContent 失败: {:?}", e))?;
            target
                .SetRoot(&visual)
                .map_err(|e| format!("Target::SetRoot 失败: {:?}", e))?;
            gpu.dcomp_device
                .Commit()
                .map_err(|e| format!("DComp Commit 失败: {:?}", e))?;

            let target_bitmap = Self::bind_swap_chain_bitmap(gpu, &swap_chain)?;
            Ok(Self {
                dcomp_device: gpu.dcomp_device.clone(),
                target,
                visual,
                swap_chain,
                target_bitmap: Some(target_bitmap),
                skip_drop_commit: false,
                width: w,
                height: h,
            })
        }
    }

    /// 批量隐藏/销毁窗口表面时跳过单次同步 `Commit`，由调用方统一执行一次 `gpu.commit_dcomp()`
    pub fn release_without_commit(mut self) {
        self.skip_drop_commit = true;
        drop(self);
    }

    fn bitmap_target_props() -> D2D1_BITMAP_PROPERTIES1 {
        D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        }
    }

    fn bind_swap_chain_bitmap(
        gpu: &GpuContext,
        swap_chain: &IDXGISwapChain1,
    ) -> Result<ID2D1Bitmap1, String> {
        unsafe {
            let dxgi_surface: IDXGISurface = swap_chain
                .GetBuffer(0)
                .map_err(|e| format!("SwapChain::GetBuffer 失败: {:?}", e))?;
            let props = Self::bitmap_target_props();
            gpu.dc
                .CreateBitmapFromDxgiSurface(&dxgi_surface, Some(&props))
                .map_err(|e| format!("CreateBitmapFromDxgiSurface 失败: {:?}", e))
        }
    }

    pub fn resize(&mut self, gpu: &GpuContext, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(2);
        let h = height.max(2);
        if w == self.width && h == self.height {
            return Ok(());
        }
        unsafe {
            gpu.dc.SetTarget(None);
            let prev_bmp = self.target_bitmap.take();
            drop(prev_bmp);
            match self.swap_chain.ResizeBuffers(
                2,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            ) {
                Ok(()) => {
                    let bmp = Self::bind_swap_chain_bitmap(gpu, &self.swap_chain)?;
                    self.target_bitmap = Some(bmp);
                    self.width = w;
                    self.height = h;
                    Ok(())
                }
                Err(e) => {
                    // 失败时尽力重新绑定原 backbuffer，避免窗口永久黑屏
                    if let Ok(bmp) = Self::bind_swap_chain_bitmap(gpu, &self.swap_chain) {
                        self.target_bitmap = Some(bmp);
                    }
                    gpu.record_hr(e.code());
                    Err(format!("ResizeBuffers 失败: {:?}", e))
                }
            }
        }
    }

    /// 在共享 `GpuContext.dc` 上执行完整帧绘制并 Present
    pub fn draw_frame(&self, gpu: &GpuContext, draw_fn: impl FnOnce(&FrameCanvas<'_>)) {
        let Some(bmp) = self.target_bitmap.as_ref() else {
            return;
        };
        unsafe {
            gpu.dc.SetTarget(bmp);
            gpu.dc.SetTransform(&Matrix3x2::identity());
            gpu.dc.BeginDraw();
            gpu.dc.Clear(Some(&Rgba::TRANSPARENT.to_d2d()));

            let canvas = FrameCanvas {
                gpu,
                width: self.width,
                height: self.height,
            };
            draw_fn(&canvas);

            if let Err(e) = gpu.dc.EndDraw(None, None) {
                gpu.record_hr(e.code());
            }
            gpu.dc.SetTarget(None);
            let hr = self.swap_chain.Present(0, DXGI_PRESENT(0));
            gpu.record_hr(hr);
        }
    }
}

impl Drop for WindowSurface {
    fn drop(&mut self) {
        unsafe {
            // 显式解除 DComp 根引用，按需 Commit 让 DWM 立即回收临时表面显存
            let _ = self.visual.SetContent(None);
            let _ = self.target.SetRoot(None);
            if !self.skip_drop_commit {
                let _ = self.dcomp_device.Commit();
            }
        }
    }
}

/// 单帧轻量绘图上下文（复用全局唯一 `ID2D1DeviceContext` 与 `ID2D1SolidColorBrush`）
pub struct FrameCanvas<'a> {
    pub gpu: &'a GpuContext,
    pub width: u32,
    pub height: u32,
}

impl<'a> FrameCanvas<'a> {
    pub fn push_clip(&self, rect: D2D_RECT_F) {
        unsafe {
            self.gpu
                .dc
                .PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn pop_clip(&self) {
        unsafe {
            self.gpu.dc.PopAxisAlignedClip();
        }
    }

    pub fn draw_bitmap(&self, bmp: &ID2D1Bitmap1, rect: D2D_RECT_F, opacity: f32, high_quality: bool) {
        let mode = if high_quality {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        } else {
            D2D1_INTERPOLATION_MODE_LINEAR
        };
        unsafe {
            self.gpu
                .dc
                .DrawBitmap(bmp, Some(&rect), opacity, mode, None, None);
        }
    }

    pub fn fill_rounded_rect(&self, rect: D2D_RECT_F, radius: f32, color: Rgba) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: radius,
                    radiusY: radius,
                },
                br,
            );
        }
    }

    pub fn draw_rounded_rect(&self, rect: D2D_RECT_F, radius: f32, stroke: f32, color: Rgba) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: radius,
                    radiusY: radius,
                },
                br,
                stroke,
                None,
            );
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, radius: f32, color: Rgba) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy },
                    radiusX: radius,
                    radiusY: radius,
                },
                br,
            );
        }
    }

    pub fn draw_line(&self, x0: f32, y0: f32, x1: f32, y1: f32, stroke: f32, color: Rgba) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.DrawLine(
                D2D_POINT_2F { x: x0, y: y0 },
                D2D_POINT_2F { x: x1, y: y1 },
                br,
                stroke,
                None,
            );
        }
    }

    pub fn draw_line_round(&self, x0: f32, y0: f32, x1: f32, y1: f32, stroke: f32, color: Rgba) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.DrawLine(
                D2D_POINT_2F { x: x0, y: y0 },
                D2D_POINT_2F { x: x1, y: y1 },
                br,
                stroke,
                self.gpu.round_stroke.as_ref(),
            );
        }
    }

    pub fn draw_dashed_rounded_rect(
        &self,
        rect: D2D_RECT_F,
        radius: f32,
        stroke: f32,
        color: Rgba,
    ) {
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: radius,
                    radiusY: radius,
                },
                br,
                stroke,
                self.gpu.dash_stroke.as_ref(),
            );
        }
    }

    pub fn draw_text(&self, text: &str, fmt: &IDWriteTextFormat, rect: D2D_RECT_F, color: Rgba) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }
        let br = self.gpu.set_color(color);
        unsafe {
            self.gpu.dc.DrawText(
                &wide,
                fmt,
                &rect,
                br,
                D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// 创建文本排版；若换行排版超出 `max_h`（例如 2 行文字溢出至第 3 行），自动在可见末行尾部插入 `…`
    unsafe fn create_fitted_text_layout(
        &self,
        wide: &[u16],
        fmt: &IDWriteTextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Option<IDWriteTextLayout> {
        let layout = self
            .gpu
            .dwrite_factory
            .CreateTextLayout(wide, fmt, max_w, max_h)
            .ok()?;

        if fmt.GetWordWrapping() == DWRITE_WORD_WRAPPING_NO_WRAP {
            return Some(layout);
        }

        let mut line_count = 0u32;
        let _ = layout.GetLineMetrics(None, &mut line_count);
        if line_count <= 1 {
            return Some(layout);
        }
        let mut lines = vec![DWRITE_LINE_METRICS::default(); line_count as usize];
        if layout
            .GetLineMetrics(Some(&mut lines), &mut line_count)
            .is_err()
        {
            return Some(layout);
        }
        let mut acc_h = 0.0f32;
        let mut visible_lines = 0usize;
        let mut visible_chars = 0usize;
        for lm in lines.iter().take(line_count as usize) {
            if visible_lines > 0 && acc_h + lm.height > max_h + 1.5 {
                break;
            }
            acc_h += lm.height;
            visible_lines += 1;
            visible_chars += lm.length as usize;
        }
        if visible_lines < line_count as usize && visible_chars > 0 {
            let mut cut = visible_chars.min(wide.len());
            // 留出 1–2 个 UTF-16 码元放省略号，并避免劈开代理对
            cut = cut.saturating_sub(1);
            while cut > 0 && (0xDC00..=0xDFFF).contains(&wide[cut]) {
                cut -= 1;
            }
            let mut truncated = Vec::with_capacity(cut + 1);
            truncated.extend_from_slice(&wide[..cut]);
            truncated.push('…' as u16);
            if let Ok(fitted) = self
                .gpu
                .dwrite_factory
                .CreateTextLayout(&truncated, fmt, max_w, max_h)
            {
                return Some(fitted);
            }
        }
        Some(layout)
    }

    /// 复用单份 `IDWriteTextLayout` 绘制阴影+正文（支持彩色 Emoji 与多行省略号）
    pub fn draw_text_shadowed(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        dpi: f32,
        color: Rgba,
    ) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }
        let max_w = (rect.right - rect.left).max(1.0);
        let max_h = (rect.bottom - rect.top).max(1.0);
        let off = (dpi / 96.0).max(1.0);
        let opts = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
        unsafe {
            if let Some(layout) = self.create_fitted_text_layout(&wide, fmt, max_w, max_h) {
                let br = self.gpu.set_color(Rgba::black(0.55 * color.a));
                self.gpu.dc.DrawTextLayout(
                    D2D_POINT_2F {
                        x: rect.left,
                        y: rect.top + off,
                    },
                    &layout,
                    br,
                    opts,
                );
                let br = self.gpu.set_color(color);
                self.gpu.dc.DrawTextLayout(
                    D2D_POINT_2F {
                        x: rect.left,
                        y: rect.top,
                    },
                    &layout,
                    br,
                    opts,
                );
            }
        }
    }

    /// 柔和 5 层弥散暗晕文字（低透明度格子/自由图标通用，支持彩色 Emoji 与多行省略号）
    pub fn draw_text_ambient_shadow(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        dpi: f32,
        color: Rgba,
    ) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }
        let max_w = (rect.right - rect.left).max(1.0);
        let max_h = (rect.bottom - rect.top).max(1.0);
        let s = (dpi / 96.0).max(1.0);
        let opts = D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
        unsafe {
            let Some(layout) = self.create_fitted_text_layout(&wide, fmt, max_w, max_h) else {
                return;
            };
            let halo_offsets = [
                (0.0, 2.6 * s, 0.24),
                (-1.2 * s, 1.8 * s, 0.14),
                (1.2 * s, 1.8 * s, 0.14),
                (0.0, -0.8 * s, 0.10),
            ];
            for (dx, dy, alpha) in halo_offsets {
                let br = self.gpu.set_color(Rgba::new(0.02, 0.03, 0.06, alpha * color.a));
                self.gpu.dc.DrawTextLayout(
                    D2D_POINT_2F {
                        x: rect.left + dx,
                        y: rect.top + dy,
                    },
                    &layout,
                    br,
                    opts,
                );
            }
            let br_near = self.gpu.set_color(Rgba::black(0.36 * color.a));
            self.gpu.dc.DrawTextLayout(
                D2D_POINT_2F {
                    x: rect.left,
                    y: rect.top + 1.1 * s,
                },
                &layout,
                br_near,
                opts,
            );
            let br_fg = self.gpu.set_color(color);
            self.gpu.dc.DrawTextLayout(
                D2D_POINT_2F {
                    x: rect.left,
                    y: rect.top,
                },
                &layout,
                br_fg,
                opts,
            );
        }
    }

    /// 桌面时钟专用文字绘制：启用 OpenType `tnum` 等宽数字防秒数跳动、不强制 `CLIP` 防斜体/手写体削边
    pub fn draw_text_clock(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        dpi: f32,
        tabular_nums: bool,
        color: Rgba,
    ) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }
        let max_w = (rect.right - rect.left).max(1.0);
        let max_h = (rect.bottom - rect.top).max(1.0);
        let s = (dpi / 96.0).max(1.0);
        let opts = D2D1_DRAW_TEXT_OPTIONS_NONE | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
        unsafe {
            let Ok(layout) = self
                .gpu
                .dwrite_factory
                .CreateTextLayout(&wide, fmt, max_w, max_h)
            else {
                return;
            };
            if tabular_nums {
                if let Ok(typo) = self.gpu.dwrite_factory.CreateTypography() {
                    let feat = DWRITE_FONT_FEATURE {
                        nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                        parameter: 1,
                    };
                    if typo.AddFontFeature(feat).is_ok() {
                        let _ = layout.SetTypography(
                            &typo,
                            DWRITE_TEXT_RANGE {
                                startPosition: 0,
                                length: wide.len() as u32,
                            },
                        );
                    }
                }
            }
            // 按字号微幅自适应阴影扩散，大字号更柔和且不出现断层重影
            let size_boost = (fmt.GetFontSize() / (48.0 * s)).clamp(0.75, 1.65);
            let ds = s * size_boost;
            let halo_offsets = [
                (0.0, 2.4 * ds, 0.22),
                (-1.1 * ds, 1.7 * ds, 0.13),
                (1.1 * ds, 1.7 * ds, 0.13),
                (0.0, -0.7 * ds, 0.09),
            ];
            for (dx, dy, alpha) in halo_offsets {
                let br = self.gpu.set_color(Rgba::new(0.02, 0.03, 0.06, alpha * color.a));
                self.gpu.dc.DrawTextLayout(
                    D2D_POINT_2F {
                        x: rect.left + dx,
                        y: rect.top + dy,
                    },
                    &layout,
                    br,
                    opts,
                );
            }
            let br_near = self.gpu.set_color(Rgba::black(0.34 * color.a));
            self.gpu.dc.DrawTextLayout(
                D2D_POINT_2F {
                    x: rect.left,
                    y: rect.top + 1.1 * ds,
                },
                &layout,
                br_near,
                opts,
            );
            let br_fg = self.gpu.set_color(color);
            self.gpu.dc.DrawTextLayout(
                D2D_POINT_2F {
                    x: rect.left,
                    y: rect.top,
                },
                &layout,
                br_fg,
                opts,
            );
        }
    }

    /// 玻璃面板底板（双层光影描边，复用缓存渐变画刷，每帧 0 次 COM 渐变分配）
    pub fn draw_glass_panel_in_rect(
        &self,
        rect: D2D_RECT_F,
        dpi: f32,
        top_color: Rgba,
        bottom_color: Rgba,
    ) {
        let radius = 12.0 * (dpi / 96.0);
        unsafe {
            let start = D2D_POINT_2F {
                x: rect.left,
                y: rect.top,
            };
            let end = D2D_POINT_2F {
                x: rect.left,
                y: rect.bottom,
            };
            if let Some(gbrush) = self
                .gpu
                .get_or_create_linear_gradient(top_color, bottom_color, start, end)
            {
                self.gpu.dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect,
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &gbrush,
                );
            }

            let stroke = (dpi / 96.0).max(1.0);
            let outer_inset = stroke * 0.5;
            // 外层深暗细轮廓（浅色壁纸下边界依然清晰利落）
            self.draw_rounded_rect(
                D2D_RECT_F {
                    left: rect.left + outer_inset,
                    top: rect.top + outer_inset,
                    right: rect.right - outer_inset,
                    bottom: rect.bottom - outer_inset,
                },
                (radius - outer_inset).max(1.0),
                stroke,
                Rgba::black((0.20 + bottom_color.a * 0.14).min(0.34)),
            );

            // 内层垂直渐变高光环（顶部白亮、底部柔和淡出）
            let inner_inset = stroke * 1.45;
            let hi_top = Rgba::white((0.22 + bottom_color.a * 0.08).min(0.30));
            let hi_bot = Rgba::white(0.06);
            if let Some(bbrush) = self
                .gpu
                .get_or_create_linear_gradient(hi_top, hi_bot, start, end)
            {
                let inner_rect = D2D_RECT_F {
                    left: rect.left + inner_inset,
                    top: rect.top + inner_inset,
                    right: rect.right - inner_inset,
                    bottom: rect.bottom - inner_inset,
                };
                let irad = (radius - inner_inset).max(1.0);
                self.gpu.dc.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: inner_rect,
                        radiusX: irad,
                        radiusY: irad,
                    },
                    &bbrush,
                    stroke * 0.9,
                    None,
                );
            }
        }
    }

    pub fn draw_glass_panel(
        &self,
        win_w: f32,
        win_h: f32,
        dpi: f32,
        top_color: Rgba,
        bottom_color: Rgba,
    ) {
        self.draw_glass_panel_in_rect(
            D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: win_w,
                bottom: win_h,
            },
            dpi,
            top_color,
            bottom_color,
        );
    }

    pub fn draw_glass_panel_opacity_in_rect(
        &self,
        rect: D2D_RECT_F,
        dpi: f32,
        opacity_pct: u8,
        draw_border_when_zero: bool,
    ) {
        let f = (opacity_pct.min(100) as f32) / 100.0;
        if opacity_pct > 0 {
            let top_a = if opacity_pct >= 100 {
                0.96
            } else {
                (f * 0.88).clamp(0.05, 0.92)
            };
            let bot_a = if opacity_pct >= 100 {
                0.99
            } else {
                (f * 0.95).clamp(0.08, 0.96)
            };
            self.draw_glass_panel_in_rect(
                rect,
                dpi,
                Rgba::new(0.11, 0.13, 0.17, top_a),
                Rgba::new(0.06, 0.07, 0.10, bot_a),
            );
        } else if draw_border_when_zero {
            let radius = 12.0 * (dpi / 96.0);
            let stroke = (dpi / 96.0).max(1.0);
            let inset = stroke * 0.5;
            self.draw_rounded_rect(
                D2D_RECT_F {
                    left: rect.left + inset,
                    top: rect.top + inset,
                    right: rect.right - inset,
                    bottom: rect.bottom - inset,
                },
                (radius - inset).max(1.0),
                stroke,
                Rgba::black(0.18),
            );
            let inner = stroke * 1.4;
            self.draw_rounded_rect(
                D2D_RECT_F {
                    left: rect.left + inner,
                    top: rect.top + inner,
                    right: rect.right - inner,
                    bottom: rect.bottom - inner,
                },
                (radius - inner).max(1.0),
                stroke * 0.85,
                Rgba::white(0.16),
            );
        }
    }

    pub fn draw_glass_panel_opacity(
        &self,
        win_w: f32,
        win_h: f32,
        dpi: f32,
        opacity_pct: u8,
        draw_border_when_zero: bool,
    ) {
        self.draw_glass_panel_opacity_in_rect(
            D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: win_w,
                bottom: win_h,
            },
            dpi,
            opacity_pct,
            draw_border_when_zero,
        );
    }

    // ---- 精细矢量图标绘制 ----

    pub fn draw_icon_plus(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let cx = rect.left + w * 0.5;
        let cy = rect.top + h * 0.5;
        let arm = w.min(h) * 0.25;
        self.draw_line_round(cx - arm, cy, cx + arm, cy, stroke * 1.15, color);
        self.draw_line_round(cx, cy - arm, cx, cy + arm, stroke * 1.15, color);
    }

    pub fn draw_icon_grid(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let cx = rect.left + w * 0.5;
        let cy = rect.top + h * 0.5;
        let cell = (w.min(h) * 0.20).max(3.0);
        let gap = cell * 0.55;
        let rad = stroke * 0.9;
        for dy in [-1.0f32, 1.0f32] {
            for dx in [-1.0f32, 1.0f32] {
                let lx = if dx < 0.0 {
                    cx - gap * 0.5 - cell
                } else {
                    cx + gap * 0.5
                };
                let ly = if dy < 0.0 {
                    cy - gap * 0.5 - cell
                } else {
                    cy + gap * 0.5
                };
                self.draw_rounded_rect(
                    D2D_RECT_F {
                        left: lx,
                        top: ly,
                        right: lx + cell,
                        bottom: ly + cell,
                    },
                    rad,
                    stroke,
                    color,
                );
            }
        }
    }

    pub fn draw_icon_list(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let x0 = rect.left + w * 0.25;
        let x1 = rect.right - w * 0.23;
        let cy = rect.top + h * 0.5;
        let dy = h * 0.19;
        for idx in [-1.0f32, 0.0f32, 1.0f32] {
            let y = cy + idx * dy;
            self.fill_circle(x0, y, stroke * 0.85, color);
            self.draw_line_round(x0 + stroke * 3.0, y, x1, y, stroke, color);
        }
    }

    /// 折叠/展开折线箭头：展开态画向上 `^`（点击收起），折叠态画向下 `v`（点击展开）
    pub fn draw_icon_chevron(&self, rect: D2D_RECT_F, collapsed: bool, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let cx = rect.left + w * 0.5;
        let cy = rect.top + h * 0.5;
        let arm = w.min(h) * 0.19;
        if collapsed {
            // 向下 v（展开）
            self.draw_line_round(cx - arm, cy - arm * 0.42, cx, cy + arm * 0.52, stroke, color);
            self.draw_line_round(cx, cy + arm * 0.52, cx + arm, cy - arm * 0.42, stroke, color);
        } else {
            // 向上 ^（收起）
            self.draw_line_round(cx - arm, cy + arm * 0.42, cx, cy - arm * 0.52, stroke, color);
            self.draw_line_round(cx, cy - arm * 0.52, cx + arm, cy + arm * 0.42, stroke, color);
        }
    }

    pub fn draw_icon_dots(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;
        let rad = stroke * 0.95;
        let step = stroke * 3.6;
        self.fill_circle(cx - step, cy, rad, color);
        self.fill_circle(cx, cy, rad, color);
        self.fill_circle(cx + step, cy, rad, color);
    }

    /// 极轻文件夹小徽标（标识磁盘映射目录格子）
    pub fn draw_mini_folder(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let top = rect.top + h * 0.24;
        let tab_r = rect.left + w * 0.45;
        self.draw_line_round(rect.left, top, tab_r, top, stroke, color);
        self.draw_line_round(tab_r, top, tab_r + w * 0.12, top + h * 0.14, stroke, color);
        self.draw_rounded_rect(
            D2D_RECT_F {
                left: rect.left,
                top: top + h * 0.14,
                right: rect.right,
                bottom: rect.bottom - h * 0.16,
            },
            stroke * 1.1,
            stroke,
            color,
        );
    }

    /// 极轻收件箱小徽标（标识「桌面未分类」实时格子）
    pub fn draw_mini_inbox(&self, rect: D2D_RECT_F, stroke: f32, color: Rgba) {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let body = D2D_RECT_F {
            left: rect.left,
            top: rect.top + h * 0.22,
            right: rect.right,
            bottom: rect.bottom - h * 0.16,
        };
        self.draw_rounded_rect(body, stroke * 1.2, stroke, color);
        let mid_y = (body.top + body.bottom) * 0.54;
        self.draw_line_round(body.left + w * 0.14, mid_y, body.left + w * 0.36, mid_y, stroke, color);
        self.draw_line_round(body.left + w * 0.36, mid_y, body.left + w * 0.44, mid_y + h * 0.12, stroke, color);
        self.draw_line_round(body.left + w * 0.44, mid_y + h * 0.12, body.left + w * 0.56, mid_y + h * 0.12, stroke, color);
        self.draw_line_round(body.left + w * 0.56, mid_y + h * 0.12, body.left + w * 0.64, mid_y, stroke, color);
        self.draw_line_round(body.left + w * 0.64, mid_y, body.right - w * 0.14, mid_y, stroke, color);
    }
}
