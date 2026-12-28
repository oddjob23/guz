//! Direct3D 11 + DXGI Flip-Sequential Composition SwapChain + DirectComposition + Direct2D surface.
//!
//! Uses a waitable frame-latency object with max latency `1` for minimal input-to-photon
//! latency at 120 Hz+ and reuses solid-color and border-gradient brushes across frames.

#![allow(dead_code)]

use crate::core::{Color, ThemeTokens};
use core::cell::Cell;
use core::mem::ManuallyDrop;
use windows::Foundation::Numerics::{Matrix3x2, Vector2};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND,
    D2D1_DASH_STYLE_SOLID, D2D1_DEBUG_LEVEL_NONE, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_GAMMA_2_2, D2D1_LINE_JOIN_ROUND, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_QUADRATIC_BEZIER_SEGMENT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1_UNIT_MODE_DIPS, D2D1CreateFactory, ID2D1Bitmap1,
    ID2D1Device, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1, ID2D1Image,
    ID2D1LinearGradientBrush, ID2D1PathGeometry, ID2D1RenderTarget, ID2D1SolidColorBrush,
    ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDesktopDevice, IDCompositionEffectGroup,
    IDCompositionScaleTransform, IDCompositionTarget, IDCompositionTransform,
    IDCompositionTranslateTransform, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
    IDXGISwapChain2,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{Interface, Result};

#[inline]
pub const fn to_d2d_color(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

#[inline]
pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

#[inline]
pub const fn with_alpha(c: Color, alpha: f32) -> Color {
    Color {
        r: c.r,
        g: c.g,
        b: c.b,
        a: alpha,
    }
}

/// Manages hardware-accelerated D2D rendering over a premultiplied DirectComposition visual.
pub struct D2DSurface {
    // Declared in dependent-before-owner order for deterministic COM teardown.
    target_bitmap: Option<ID2D1Bitmap1>,
    brush: ID2D1SolidColorBrush,
    border_brush_dark: ID2D1LinearGradientBrush,
    border_brush_light: ID2D1LinearGradientBrush,
    round_stroke: ID2D1StrokeStyle,
    sparkle_geo: ID2D1PathGeometry,
    dc: ID2D1DeviceContext,
    _d2d_device: ID2D1Device,
    _d2d_factory: ID2D1Factory1,
    effect_group: IDCompositionEffectGroup,
    translate_transform: IDCompositionTranslateTransform,
    scale_transform: IDCompositionScaleTransform,
    _root_visual: IDCompositionVisual,
    _dcomp_target: IDCompositionTarget,
    dcomp_device: IDCompositionDesktopDevice,
    _swap_chain2: IDXGISwapChain2,
    swap_chain: IDXGISwapChain1,
    _dxgi_device: IDXGIDevice,
    _d3d_device: ID3D11Device,
    latency_event: HANDLE,
    has_latency_token: Cell<bool>,
    cached_border_h: f32,
    last_visual_transform: Cell<Option<(f32, f32, f32, f32, f32)>>,
    width_px: u32,
    height_px: u32,
    dpi_scale: f32,
}

impl D2DSurface {
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, dpi_scale: f32) -> Result<Self> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        let scale = if dpi_scale.is_finite() && dpi_scale > 0.25 {
            dpi_scale
        } else {
            1.0
        };

        let d3d_device = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device.cast()?;

        let adapter = unsafe { dxgi_device.GetAdapter()? };
        let dxgi_factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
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
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };

        let swap_chain = unsafe { dxgi_factory.CreateSwapChainForComposition(&dxgi_device, &sc_desc, None)? };
        let swap_chain2: IDXGISwapChain2 = swap_chain.cast()?;
        unsafe {
            let _ = swap_chain2.SetMaximumFrameLatency(1);
        }
        let latency_event = unsafe { swap_chain2.GetFrameLatencyWaitableObject() };

        // DirectComposition tree: target -> root_visual(transform + opacity) -> swap_chain
        let dcomp_device: IDCompositionDesktopDevice =
            unsafe { DCompositionCreateDevice2(&dxgi_device)? };
        let dcomp_target = unsafe { dcomp_device.CreateTargetForHwnd(hwnd, true)? };
        let root_visual = unsafe { dcomp_device.CreateVisual()? };

        let scale_transform = unsafe { dcomp_device.CreateScaleTransform()? };
        let translate_transform = unsafe { dcomp_device.CreateTranslateTransform()? };
        let transforms: [Option<IDCompositionTransform>; 2] = [
            Some(scale_transform.cast()?),
            Some(translate_transform.cast()?),
        ];
        let transform_group = unsafe { dcomp_device.CreateTransformGroup(&transforms)? };

        let effect_group = unsafe { dcomp_device.CreateEffectGroup()? };
        unsafe {
            effect_group.SetOpacity2(1.0)?;
            root_visual.SetTransform(&transform_group)?;
            root_visual.SetEffect(&effect_group)?;
            root_visual.SetContent(&swap_chain)?;
            dcomp_target.SetRoot(&root_visual)?;
            dcomp_device.Commit()?;
        }

        // Direct2D device context bound to the DXGI device.
        let factory_opts = D2D1_FACTORY_OPTIONS {
            debugLevel: D2D1_DEBUG_LEVEL_NONE,
        };
        let d2d_factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&factory_opts))? };
        let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device)? };
        let dc = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)? };

        let dpi = 96.0 * scale;
        unsafe {
            dc.SetUnitMode(D2D1_UNIT_MODE_DIPS);
            dc.SetDpi(dpi, dpi);
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            // Grayscale AA is required for premultiplied transparent composition surfaces.
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }

        let target_bitmap = create_target_bitmap(&dc, &swap_chain, dpi)?;
        unsafe {
            dc.SetTarget(&target_bitmap);
        }

        let rt: &ID2D1RenderTarget = &dc;
        let brush = unsafe { rt.CreateSolidColorBrush(&rgba(255, 255, 255, 1.0), None)? };

        let initial_h_dp = h as f32 / scale;
        let border_brush_dark = create_border_gradient(rt, &ThemeTokens::DARK, initial_h_dp)?;
        let border_brush_light = create_border_gradient(rt, &ThemeTokens::LIGHT, initial_h_dp)?;

        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 4.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        let round_stroke = unsafe { ID2D1Factory::CreateStrokeStyle(&d2d_factory, &stroke_props, None)? };
        let sparkle_geo = create_sparkle_geometry(&d2d_factory)?;

        Ok(Self {
            target_bitmap: Some(target_bitmap),
            brush,
            border_brush_dark,
            border_brush_light,
            round_stroke,
            sparkle_geo,
            dc,
            _d2d_device: d2d_device,
            _d2d_factory: d2d_factory,
            effect_group,
            translate_transform,
            scale_transform,
            _root_visual: root_visual.into(),
            _dcomp_target: dcomp_target,
            dcomp_device,
            _swap_chain2: swap_chain2,
            swap_chain,
            _dxgi_device: dxgi_device,
            _d3d_device: d3d_device,
            latency_event,
            has_latency_token: Cell::new(false),
            cached_border_h: initial_h_dp,
            last_visual_transform: Cell::new(None),
            width_px: w,
            height_px: h,
            dpi_scale: scale,
        })
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi_scale: f32) -> Result<()> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        let scale = if dpi_scale.is_finite() && dpi_scale > 0.25 {
            dpi_scale
        } else {
            self.dpi_scale
        };
        let dpi = 96.0 * scale;
        let dpi_changed = (scale - self.dpi_scale).abs() >= 0.001;

        // Avoid expensive DXGI ResizeBuffers churn while morphing height inside allocated capacity.
        if !dpi_changed && w == self.width_px && h <= self.height_px {
            return Ok(());
        }

        self.dpi_scale = scale;
        let target_h = if dpi_changed {
            h
        } else {
            h.max(self.height_px)
        };

        if w != self.width_px || target_h != self.height_px {
            // Release all references to the swap chain backbuffer before ResizeBuffers.
            unsafe {
                self.dc.SetTarget(None::<&ID2D1Image>);
            }
            self.target_bitmap = None;

            unsafe {
                self.swap_chain.ResizeBuffers(
                    2,
                    w,
                    target_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                )?;
            }

            let bitmap = create_target_bitmap(&self.dc, &self.swap_chain, dpi)?;
            unsafe {
                self.dc.SetDpi(dpi, dpi);
                self.dc.SetTarget(&bitmap);
            }
            self.target_bitmap = Some(bitmap);
            self.width_px = w;
            self.height_px = target_h;
            self.has_latency_token.set(false);
        } else {
            unsafe {
                self.dc.SetDpi(dpi, dpi);
            }
        }

        Ok(())
    }

    /// Updates compositor-side scale, vertical offset (dp), and opacity without re-rasterizing text.
    pub fn set_visual_transform(
        &self,
        scale: f32,
        y_offset_dp: f32,
        opacity: f32,
        center_x_px: f32,
        center_y_px: f32,
    ) {
        let s = if scale.is_finite() {
            scale.clamp(0.5, 1.5)
        } else {
            1.0
        };
        let y_px = if y_offset_dp.is_finite() {
            y_offset_dp * self.dpi_scale
        } else {
            0.0
        };
        let op = if opacity.is_finite() {
            opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };

        let next = (s, y_px, op, center_x_px, center_y_px);
        if let Some(prev) = self.last_visual_transform.get() {
            if (prev.0 - next.0).abs() < 1e-4
                && (prev.1 - next.1).abs() < 0.05
                && (prev.2 - next.2).abs() < 1e-4
                && (prev.3 - next.3).abs() < 0.1
                && (prev.4 - next.4).abs() < 0.1
            {
                return;
            }
        }
        self.last_visual_transform.set(Some(next));

        unsafe {
            let _ = self.scale_transform.SetCenterX2(center_x_px);
            let _ = self.scale_transform.SetCenterY2(center_y_px);
            let _ = self.scale_transform.SetScaleX2(s);
            let _ = self.scale_transform.SetScaleY2(s);
            let _ = self.translate_transform.SetOffsetY2(y_px);
            let _ = self.effect_group.SetOpacity2(op);
        }
    }

    #[inline]
    pub fn begin_draw(&self) -> &ID2D1DeviceContext {
        let clear = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        unsafe {
            self.dc.BeginDraw();
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.Clear(Some(&clear));
        }
        &self.dc
    }

    pub fn end_draw_and_present(&self, sync_interval: u32) -> Result<()> {
        unsafe {
            self.dc.EndDraw(None, None)?;
            self.swap_chain.Present(sync_interval, DXGI_PRESENT(0)).ok()?;
            self.has_latency_token.set(false);
            self.dcomp_device.Commit()?;
        }
        Ok(())
    }

    #[inline]
    pub fn wait_for_frame_latency(&self, timeout_ms: u32) {
        if self.has_latency_token.get() || self.latency_event.is_invalid() {
            return;
        }
        let res = unsafe { WaitForSingleObject(self.latency_event, timeout_ms) };
        if res == WAIT_OBJECT_0 {
            self.has_latency_token.set(true);
        }
    }

    #[inline]
    pub fn device_context(&self) -> &ID2D1DeviceContext {
        &self.dc
    }

    #[inline]
    pub fn brush(&self) -> &ID2D1SolidColorBrush {
        &self.brush
    }

    #[inline]
    pub fn set_brush_color(&self, color: Color) -> &ID2D1SolidColorBrush {
        let d2d = to_d2d_color(color);
        unsafe {
            self.brush.SetColor(&d2d);
        }
        &self.brush
    }

    #[inline]
    pub fn round_stroke(&self) -> &ID2D1StrokeStyle {
        &self.round_stroke
    }

    #[inline]
    pub fn sparkle_geo(&self) -> &ID2D1PathGeometry {
        &self.sparkle_geo
    }

    /// Returns the cached vertical specular border gradient brush matched to `height_dp`.
    pub fn border_brush(&mut self, is_dark: bool, height_dp: f32) -> &ID2D1LinearGradientBrush {
        if (height_dp - self.cached_border_h).abs() > 0.25 {
            let end = Vector2 { x: 0.0, y: height_dp };
            unsafe {
                self.border_brush_dark.SetEndPoint(end);
                self.border_brush_light.SetEndPoint(end);
            }
            self.cached_border_h = height_dp;
        }
        if is_dark {
            &self.border_brush_dark
        } else {
            &self.border_brush_light
        }
    }

    #[inline]
    pub fn width_px(&self) -> u32 {
        self.width_px
    }

    #[inline]
    pub fn height_px(&self) -> u32 {
        self.height_px
    }

    #[inline]
    pub fn dpi_scale(&self) -> f32 {
        self.dpi_scale
    }
}

impl Drop for D2DSurface {
    fn drop(&mut self) {
        unsafe {
            self.dc.SetTarget(None::<&ID2D1Image>);
        }
        self.target_bitmap = None;
        if !self.latency_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.latency_event);
            }
            self.latency_event = HANDLE::default();
        }
    }
}

fn create_d3d11_device() -> Result<ID3D11Device> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;

    let hw = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    };
    if hw.is_ok() {
        if let Some(d) = device {
            return Ok(d);
        }
    }

    // Software WARP fallback for headless/sandboxed or virtual adapters.
    let mut warp_device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut warp_device),
            None,
            None,
        )?;
    }
    warp_device.ok_or_else(|| {
        windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005u32 as i32))
    })
}

fn create_target_bitmap(
    dc: &ID2D1DeviceContext,
    swap_chain: &IDXGISwapChain1,
    dpi: f32,
) -> Result<ID2D1Bitmap1> {
    let surface: IDXGISurface = unsafe { swap_chain.GetBuffer(0)? };
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };
    unsafe { dc.CreateBitmapFromDxgiSurface(&surface, Some(&props)) }
}

fn create_border_gradient(
    rt: &ID2D1RenderTarget,
    tokens: &ThemeTokens,
    height_dp: f32,
) -> Result<ID2D1LinearGradientBrush> {
    let stops = [
        D2D1_GRADIENT_STOP {
            position: 0.0,
            color: to_d2d_color(tokens.border_top),
        },
        D2D1_GRADIENT_STOP {
            position: 0.35,
            color: to_d2d_color(with_alpha(
                tokens.border_top,
                (tokens.border_top.a * 0.65).max(tokens.border_bottom.a),
            )),
        },
        D2D1_GRADIENT_STOP {
            position: 1.0,
            color: to_d2d_color(tokens.border_bottom),
        },
    ];
    let collection =
        unsafe { rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)? };
    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
        startPoint: Vector2 { x: 0.0, y: 0.0 },
        endPoint: Vector2 {
            x: 0.0,
            y: height_dp.max(1.0),
        },
    };
    unsafe { rt.CreateLinearGradientBrush(&props, None, &collection) }
}

/// Builds a reusable unit 4-point sparkle star geometry centered at `(0, 0)` with radius `1.0`.
fn create_sparkle_geometry(factory: &ID2D1Factory1) -> Result<ID2D1PathGeometry> {
    let geo = unsafe { ID2D1Factory::CreatePathGeometry(factory)? };
    let sink = unsafe { geo.Open()? };
    let c = 0.16f32;
    unsafe {
        sink.BeginFigure(Vector2 { x: 0.0, y: -1.0 }, D2D1_FIGURE_BEGIN_FILLED);
        sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
            point1: Vector2 { x: c, y: -c },
            point2: Vector2 { x: 1.0, y: 0.0 },
        });
        sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
            point1: Vector2 { x: c, y: c },
            point2: Vector2 { x: 0.0, y: 1.0 },
        });
        sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
            point1: Vector2 { x: -c, y: c },
            point2: Vector2 { x: -1.0, y: 0.0 },
        });
        sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
            point1: Vector2 { x: -c, y: -c },
            point2: Vector2 { x: 0.0, y: -1.0 },
        });
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
    }
    Ok(geo)
}
