//! Shelf-packed 1024x1024 premultiplied BGRA icon atlas (4 MB VRAM for up to 256 64x64 icons)
//! with crisp geometric vector fallback glyphs for every `BuiltinIcon`.

#![allow(dead_code)]

use crate::core::{BuiltinIcon, Color, IconRef, ThemeTokens};
use crate::render::surface::{to_d2d_color, with_alpha};
use core::mem::ManuallyDrop;
use std::collections::HashMap;
use windows::Foundation::Numerics::Vector2;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_RECT_U, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_ELLIPSE,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT, ID2D1DeviceContext, ID2D1Bitmap1,
    ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

const INITIAL_ATLAS_SIZE: u32 = 512;
const MAX_ATLAS_SIZE: u32 = 1024;
const ATLAS_PAD: u32 = 1;

/// Pixel coordinates inside the atlas texture.
#[derive(Debug, Clone, Copy)]
pub struct AtlasRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl AtlasRect {
    #[inline]
    pub const fn to_d2d_rect(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

/// GPU icon atlas lazily allocated on first shell-icon upload.
pub struct IconAtlas {
    bitmap: Option<ID2D1Bitmap1>,
    entries: HashMap<String, AtlasRect>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
    atlas_size: u32,
}

impl Default for IconAtlas {
    fn default() -> Self {
        Self::new()
    }
}

impl IconAtlas {
    pub fn new() -> Self {
        Self {
            bitmap: None,
            entries: HashMap::with_capacity(64),
            cursor_x: ATLAS_PAD,
            cursor_y: ATLAS_PAD,
            shelf_h: 0,
            atlas_size: INITIAL_ATLAS_SIZE,
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Shelf-packs and uploads a premultiplied BGRA8 icon into the GPU atlas.
    /// Returns `(Some(rect), evicted)` where `evicted` is `true` only if the 1024x1024 atlas
    /// wrapped around and cleared older icons.
    pub fn insert_bgra(
        &mut self,
        dc: &ID2D1DeviceContext,
        key: &str,
        width: u32,
        height: u32,
        premul_bgra: &[u8],
    ) -> (Option<AtlasRect>, bool) {
        if let Some(&existing) = self.entries.get(key) {
            return (Some(existing), false);
        }
        if width == 0 || height == 0 || width > 256 || height > 256 {
            return (None, false);
        }
        let Some(pitch) = width.checked_mul(4) else {
            return (None, false);
        };
        let Some(required) = (pitch as usize).checked_mul(height as usize) else {
            return (None, false);
        };
        if premul_bgra.len() < required {
            return (None, false);
        }

        if self.ensure_bitmap(dc).is_none() {
            return (None, false);
        }

        let mut evicted = false;
        // Advance to next shelf if needed.
        if self.cursor_x + width + ATLAS_PAD > self.atlas_size {
            self.cursor_x = ATLAS_PAD;
            self.cursor_y = self.cursor_y.saturating_add(self.shelf_h + ATLAS_PAD);
            self.shelf_h = 0;
        }
        if self.cursor_y + height + ATLAS_PAD > self.atlas_size {
            if self.atlas_size < MAX_ATLAS_SIZE {
                // Promote lazily from 512x512 (1 MB) to 1024x1024 (4 MB), preserving all GPU tiles.
                let old_bmp = self.bitmap.take();
                self.atlas_size = MAX_ATLAS_SIZE;
                if self.ensure_bitmap(dc).is_none() {
                    self.bitmap = old_bmp;
                    self.atlas_size = INITIAL_ATLAS_SIZE;
                    return (None, false);
                }
                if let (Some(new_bmp), Some(old_bmp)) = (&self.bitmap, &old_bmp) {
                    let copied = unsafe { new_bmp.CopyFromBitmap(None, old_bmp, None) }.is_ok();
                    if !copied {
                        self.entries.clear();
                        self.cursor_x = ATLAS_PAD;
                        self.cursor_y = ATLAS_PAD;
                        self.shelf_h = 0;
                        evicted = true;
                    }
                }
            } else {
                // Evict stale icons and wrap cleanly instead of permanently failing future uploads.
                self.entries.clear();
                self.cursor_x = ATLAS_PAD;
                self.cursor_y = ATLAS_PAD;
                self.shelf_h = 0;
                evicted = true;
            }
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        let dst = D2D_RECT_U {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        };

        let Some(bitmap) = self.bitmap.as_ref() else {
            return (None, evicted);
        };
        if unsafe { bitmap.CopyFromMemory(Some(&dst), premul_bgra.as_ptr().cast(), pitch) }.is_err()
        {
            return (None, evicted);
        }

        self.cursor_x += width + ATLAS_PAD;
        if height > self.shelf_h {
            self.shelf_h = height;
        }

        let rect = AtlasRect {
            x: x as f32,
            y: y as f32,
            w: width as f32,
            h: height as f32,
        };
        self.entries.insert(key.to_owned(), rect);
        (Some(rect), evicted)
    }

    fn ensure_bitmap(&mut self, dc: &ID2D1DeviceContext) -> Option<()> {
        if self.bitmap.is_some() {
            return Some(());
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let size = D2D_SIZE_U {
            width: self.atlas_size,
            height: self.atlas_size,
        };
        let bmp = unsafe { dc.CreateBitmap(size, None, 0, &props).ok()? };
        self.bitmap = Some(bmp);
        Some(())
    }

    /// Draws a shell icon from the atlas, a color swatch, or a crisp vector builtin glyph.
    pub fn draw_icon(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        stroke: &ID2D1StrokeStyle,
        icon: &IconRef,
        rect: D2D_RECT_F,
        tokens: &ThemeTokens,
    ) {
        match icon {
            IconRef::ShellPath(path) => {
                if let (Some(bmp), Some(&src_uv)) = (&self.bitmap, self.entries.get(path.as_str())) {
                    let src = src_uv.to_d2d_rect();
                    unsafe {
                        dc.DrawBitmap(
                            bmp,
                            Some(&rect),
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            Some(&src),
                            None,
                        );
                    }
                } else {
                    draw_builtin_icon(dc, brush, stroke, BuiltinIcon::App, rect, tokens);
                }
            }
            IconRef::Color([r, g, b, a]) => {
                draw_color_swatch_icon(dc, brush, [*r, *g, *b, *a], rect, tokens);
            }
            IconRef::Builtin(kind) => {
                draw_builtin_icon(dc, brush, stroke, *kind, rect, tokens);
            }
        }
    }
}

fn draw_color_swatch_icon(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    rgba: [u8; 4],
    rect: D2D_RECT_F,
    tokens: &ThemeTokens,
) {
    let rt: &ID2D1RenderTarget = dc;
    let radius = ((rect.right - rect.left) * 0.24).clamp(4.0, 10.0);
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    };
    let swatch = Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3] as f32 / 255.0);
    let swatch_d2d = to_d2d_color(swatch);
    let border_d2d = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.24)
    } else {
        Color::rgba(15, 23, 42, 0.18)
    });
    unsafe {
        brush.SetColor(&swatch_d2d);
        rt.FillRoundedRectangle(&rr, brush);
        brush.SetColor(&border_d2d);
        rt.DrawRoundedRectangle(&rr, brush, 1.0, None);
    }
}

/// Draws a refined geometric vector icon (optionally inside a subtle rounded tile).
pub fn draw_builtin_icon(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    kind: BuiltinIcon,
    rect: D2D_RECT_F,
    tokens: &ThemeTokens,
) {
    draw_builtin_icon_styled(dc, brush, stroke, kind, rect, tokens, false, None);
}

/// Draws a geometric vector icon with optional tile backdrop or custom foreground color.
#[allow(clippy::too_many_arguments)]
pub fn draw_builtin_icon_styled(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    kind: BuiltinIcon,
    rect: D2D_RECT_F,
    tokens: &ThemeTokens,
    show_tile: bool,
    fg_override: Option<Color>,
) {
    let rt: &ID2D1RenderTarget = dc;
    let w = (rect.right - rect.left).max(1.0);
    let h = (rect.bottom - rect.top).max(1.0);
    let s = w.min(h);
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;

    let (tile_bg, default_fg) = match kind {
        BuiltinIcon::Calc | BuiltinIcon::Monitor | BuiltinIcon::Window | BuiltinIcon::Link => {
            (tokens.accent_soft, tokens.accent)
        }
        BuiltinIcon::Power | BuiltinIcon::Trash => (with_alpha(tokens.danger, 0.16), tokens.danger),
        BuiltinIcon::Warning => (with_alpha(tokens.warning, 0.18), tokens.warning),
        BuiltinIcon::Shield => (with_alpha(tokens.success, 0.18), tokens.success),
        BuiltinIcon::Terminal | BuiltinIcon::Keyboard | BuiltinIcon::Globe => (
            if tokens.is_dark {
                Color::rgba(255, 255, 255, 0.08)
            } else {
                Color::rgba(15, 23, 42, 0.06)
            },
            tokens.text_primary,
        ),
        _ => (
            if tokens.is_dark {
                Color::rgba(255, 255, 255, 0.07)
            } else {
                Color::rgba(15, 23, 42, 0.06)
            },
            tokens.text_secondary,
        ),
    };
    let fg = fg_override.unwrap_or(default_fg);

    let fg_c = to_d2d_color(fg);
    let sw = (s * 0.056).clamp(1.25, 2.0);

    unsafe {
        if show_tile {
            let tile_rr = D2D1_ROUNDED_RECT {
                rect,
                radiusX: (s * 0.26).clamp(5.0, 12.0),
                radiusY: (s * 0.26).clamp(5.0, 12.0),
            };
            let tile_c = to_d2d_color(tile_bg);
            brush.SetColor(&tile_c);
            rt.FillRoundedRectangle(&tile_rr, brush);
        }
        brush.SetColor(&fg_c);
    }

    let u = s * if show_tile { 0.27 } else { 0.34 };
    match kind {
        BuiltinIcon::App => {
            let g = u * 0.22;
            let cell = u - g * 0.5;
            for &(ox, oy) in &[(-u, -u), (g * 0.5, -u), (-u, g * 0.5), (g * 0.5, g * 0.5)] {
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: cx + ox,
                        top: cy + oy,
                        right: cx + ox + cell,
                        bottom: cy + oy + cell,
                    },
                    radiusX: cell * 0.24,
                    radiusY: cell * 0.24,
                };
                unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            }
        }
        BuiltinIcon::File => {
            let l = cx - u * 0.78;
            let r = cx + u * 0.78;
            let t = cy - u * 0.96;
            let b = cy + u * 0.96;
            let fold = u * 0.48;
            line(rt, brush, stroke, sw, l, t, r - fold, t);
            line(rt, brush, stroke, sw, r - fold, t, r, t + fold);
            line(rt, brush, stroke, sw, r, t + fold, r, b);
            line(rt, brush, stroke, sw, r, b, l, b);
            line(rt, brush, stroke, sw, l, b, l, t);
            line(rt, brush, stroke, sw * 0.85, l + u * 0.34, cy - u * 0.05, r - u * 0.34, cy - u * 0.05);
            line(rt, brush, stroke, sw * 0.85, l + u * 0.34, cy + u * 0.38, r - u * 0.52, cy + u * 0.38);
        }
        BuiltinIcon::Folder => {
            let l = cx - u;
            let r = cx + u;
            let t = cy - u * 0.74;
            let b = cy + u * 0.78;
            line(rt, brush, stroke, sw, l, t, cx - u * 0.2, t);
            line(rt, brush, stroke, sw, cx - u * 0.2, t, cx + u * 0.05, t + u * 0.30);
            line(rt, brush, stroke, sw, cx + u * 0.05, t + u * 0.30, r, t + u * 0.30);
            line(rt, brush, stroke, sw, r, t + u * 0.30, r, b);
            line(rt, brush, stroke, sw, r, b, l, b);
            line(rt, brush, stroke, sw, l, b, l, t);
        }
        BuiltinIcon::Calc => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.86,
                    top: cy - u * 0.96,
                    right: cx + u * 0.86,
                    bottom: cy + u * 0.96,
                },
                radiusX: u * 0.24,
                radiusY: u * 0.24,
            };
            unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            // Top bar (+ / - / =)
            line(rt, brush, stroke, sw, cx - u * 0.45, cy - u * 0.46, cx + u * 0.45, cy - u * 0.46);
            line(rt, brush, stroke, sw, cx - u * 0.45, cy + u * 0.22, cx - u * 0.08, cy + u * 0.22);
            line(rt, brush, stroke, sw, cx - u * 0.265, cy + u * 0.03, cx - u * 0.265, cy + u * 0.41);
            line(rt, brush, stroke, sw, cx + u * 0.14, cy + u * 0.14, cx + u * 0.48, cy + u * 0.14);
            line(rt, brush, stroke, sw, cx + u * 0.14, cy + u * 0.40, cx + u * 0.48, cy + u * 0.40);
        }
        BuiltinIcon::Monitor => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 1.05,
                    top: cy - u * 0.78,
                    right: cx + u * 1.05,
                    bottom: cy + u * 0.44,
                },
                radiusX: u * 0.18,
                radiusY: u * 0.18,
            };
            unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            line(rt, brush, stroke, sw, cx, cy + u * 0.46, cx, cy + u * 0.86);
            line(rt, brush, stroke, sw, cx - u * 0.52, cy + u * 0.86, cx + u * 0.52, cy + u * 0.86);
        }
        BuiltinIcon::Audio => {
            // Speaker trapezoid + sound arcs
            line(rt, brush, stroke, sw, cx - u * 0.86, cy - u * 0.30, cx - u * 0.42, cy - u * 0.30);
            line(rt, brush, stroke, sw, cx - u * 0.42, cy - u * 0.30, cx + u * 0.05, cy - u * 0.76);
            line(rt, brush, stroke, sw, cx + u * 0.05, cy - u * 0.76, cx + u * 0.05, cy + u * 0.76);
            line(rt, brush, stroke, sw, cx + u * 0.05, cy + u * 0.76, cx - u * 0.42, cy + u * 0.30);
            line(rt, brush, stroke, sw, cx - u * 0.42, cy + u * 0.30, cx - u * 0.86, cy + u * 0.30);
            line(rt, brush, stroke, sw, cx - u * 0.86, cy + u * 0.30, cx - u * 0.86, cy - u * 0.30);
            line(rt, brush, stroke, sw, cx + u * 0.42, cy - u * 0.32, cx + u * 0.54, cy);
            line(rt, brush, stroke, sw, cx + u * 0.54, cy, cx + u * 0.42, cy + u * 0.32);
            line(rt, brush, stroke, sw, cx + u * 0.72, cy - u * 0.62, cx + u * 0.92, cy);
            line(rt, brush, stroke, sw, cx + u * 0.92, cy, cx + u * 0.72, cy + u * 0.62);
        }
        BuiltinIcon::Settings => {
            let outer = D2D1_ELLIPSE {
                point: Vector2 { x: cx, y: cy },
                radiusX: u * 0.64,
                radiusY: u * 0.64,
            };
            let inner = D2D1_ELLIPSE {
                point: Vector2 { x: cx, y: cy },
                radiusX: u * 0.28,
                radiusY: u * 0.28,
            };
            unsafe {
                rt.DrawEllipse(&outer, brush, sw, stroke);
                rt.DrawEllipse(&inner, brush, sw, stroke);
            }
            for i in 0..8 {
                let ang = (i as f32) * core::f32::consts::FRAC_PI_4;
                let (sin, cos) = ang.sin_cos();
                line(
                    rt,
                    brush,
                    stroke,
                    sw,
                    cx + cos * u * 0.66,
                    cy + sin * u * 0.66,
                    cx + cos * u * 0.94,
                    cy + sin * u * 0.94,
                );
            }
        }
        BuiltinIcon::Clipboard => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.78,
                    top: cy - u * 0.72,
                    right: cx + u * 0.78,
                    bottom: cy + u * 0.94,
                },
                radiusX: u * 0.2,
                radiusY: u * 0.2,
            };
            let clip = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.36,
                    top: cy - u * 0.94,
                    right: cx + u * 0.36,
                    bottom: cy - u * 0.56,
                },
                radiusX: u * 0.14,
                radiusY: u * 0.14,
            };
            unsafe {
                rt.DrawRoundedRectangle(&rr, brush, sw, stroke);
                rt.FillRoundedRectangle(&clip, brush);
            }
            line(rt, brush, stroke, sw * 0.85, cx - u * 0.4, cy - u * 0.08, cx + u * 0.4, cy - u * 0.08);
            line(rt, brush, stroke, sw * 0.85, cx - u * 0.4, cy + u * 0.34, cx + u * 0.22, cy + u * 0.34);
        }
        BuiltinIcon::Power => {
            // Segmented circular arc open at the top + vertical power stem.
            let segs = 12usize;
            let r = u * 0.78;
            let start = -core::f32::consts::FRAC_PI_2 + 0.55;
            let end = start + (core::f32::consts::TAU - 1.10);
            for i in 0..segs {
                let t0 = start + (end - start) * (i as f32 / segs as f32);
                let t1 = start + (end - start) * ((i + 1) as f32 / segs as f32);
                line(
                    rt,
                    brush,
                    stroke,
                    sw,
                    cx + t0.cos() * r,
                    cy + t0.sin() * r,
                    cx + t1.cos() * r,
                    cy + t1.sin() * r,
                );
            }
            line(rt, brush, stroke, sw, cx, cy - u * 0.96, cx, cy - u * 0.14);
        }
        BuiltinIcon::Terminal => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.96,
                    top: cy - u * 0.78,
                    right: cx + u * 0.96,
                    bottom: cy + u * 0.78,
                },
                radiusX: u * 0.22,
                radiusY: u * 0.22,
            };
            unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            line(rt, brush, stroke, sw, cx - u * 0.54, cy - u * 0.28, cx - u * 0.18, cy);
            line(rt, brush, stroke, sw, cx - u * 0.18, cy, cx - u * 0.54, cy + u * 0.28);
            line(rt, brush, stroke, sw, cx + u * 0.04, cy + u * 0.28, cx + u * 0.54, cy + u * 0.28);
        }
        BuiltinIcon::Window => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.96,
                    top: cy - u * 0.78,
                    right: cx + u * 0.96,
                    bottom: cy + u * 0.78,
                },
                radiusX: u * 0.20,
                radiusY: u * 0.20,
            };
            unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            line(rt, brush, stroke, sw, cx - u * 0.92, cy - u * 0.28, cx + u * 0.92, cy - u * 0.28);
            line(rt, brush, stroke, sw * 0.9, cx, cy - u * 0.28, cx, cy + u * 0.76);
        }
        BuiltinIcon::Link => {
            let a = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.92,
                    top: cy - u * 0.26,
                    right: cx + u * 0.18,
                    bottom: cy + u * 0.56,
                },
                radiusX: u * 0.36,
                radiusY: u * 0.36,
            };
            let b = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 0.18,
                    top: cy - u * 0.56,
                    right: cx + u * 0.92,
                    bottom: cy + u * 0.26,
                },
                radiusX: u * 0.36,
                radiusY: u * 0.36,
            };
            unsafe {
                rt.DrawRoundedRectangle(&a, brush, sw, stroke);
                rt.DrawRoundedRectangle(&b, brush, sw, stroke);
            }
        }
        BuiltinIcon::Pin => {
            line(rt, brush, stroke, sw, cx - u * 0.52, cy - u * 0.72, cx + u * 0.52, cy - u * 0.72);
            line(rt, brush, stroke, sw, cx - u * 0.34, cy - u * 0.72, cx - u * 0.44, cy + u * 0.04);
            line(rt, brush, stroke, sw, cx + u * 0.34, cy - u * 0.72, cx + u * 0.44, cy + u * 0.04);
            line(rt, brush, stroke, sw, cx - u * 0.66, cy + u * 0.08, cx + u * 0.66, cy + u * 0.08);
            line(rt, brush, stroke, sw, cx, cy + u * 0.08, cx, cy + u * 0.94);
        }
        BuiltinIcon::Shield => {
            line(rt, brush, stroke, sw, cx, cy - u * 0.94, cx + u * 0.78, cy - u * 0.56);
            line(rt, brush, stroke, sw, cx + u * 0.78, cy - u * 0.56, cx + u * 0.64, cy + u * 0.28);
            line(rt, brush, stroke, sw, cx + u * 0.64, cy + u * 0.28, cx, cy + u * 0.94);
            line(rt, brush, stroke, sw, cx, cy + u * 0.94, cx - u * 0.64, cy + u * 0.28);
            line(rt, brush, stroke, sw, cx - u * 0.64, cy + u * 0.28, cx - u * 0.78, cy - u * 0.56);
            line(rt, brush, stroke, sw, cx - u * 0.78, cy - u * 0.56, cx, cy - u * 0.94);
            line(rt, brush, stroke, sw, cx - u * 0.30, cy + u * 0.02, cx - u * 0.06, cy + u * 0.28);
            line(rt, brush, stroke, sw, cx - u * 0.06, cy + u * 0.28, cx + u * 0.36, cy - u * 0.24);
        }
        BuiltinIcon::Warning => {
            line(rt, brush, stroke, sw, cx, cy - u * 0.88, cx + u * 0.92, cy + u * 0.76);
            line(rt, brush, stroke, sw, cx + u * 0.92, cy + u * 0.76, cx - u * 0.92, cy + u * 0.76);
            line(rt, brush, stroke, sw, cx - u * 0.92, cy + u * 0.76, cx, cy - u * 0.88);
            line(rt, brush, stroke, sw, cx, cy - u * 0.26, cx, cy + u * 0.26);
            let dot = D2D1_ELLIPSE {
                point: Vector2 {
                    x: cx,
                    y: cy + u * 0.52,
                },
                radiusX: sw * 0.58,
                radiusY: sw * 0.58,
            };
            unsafe { rt.FillEllipse(&dot, brush) };
        }
        BuiltinIcon::Trash => {
            // Crisp trash can matching the Action Drawer Hold-to-Delete row.
            line(rt, brush, stroke, sw, cx - u * 0.84, cy - u * 0.54, cx + u * 0.84, cy - u * 0.54);
            line(rt, brush, stroke, sw, cx - u * 0.34, cy - u * 0.54, cx - u * 0.26, cy - u * 0.88);
            line(rt, brush, stroke, sw, cx - u * 0.26, cy - u * 0.88, cx + u * 0.26, cy - u * 0.88);
            line(rt, brush, stroke, sw, cx + u * 0.26, cy - u * 0.88, cx + u * 0.34, cy - u * 0.54);
            line(rt, brush, stroke, sw, cx - u * 0.64, cy - u * 0.54, cx - u * 0.52, cy + u * 0.88);
            line(rt, brush, stroke, sw, cx - u * 0.52, cy + u * 0.88, cx + u * 0.52, cy + u * 0.88);
            line(rt, brush, stroke, sw, cx + u * 0.52, cy + u * 0.88, cx + u * 0.64, cy - u * 0.54);
            line(rt, brush, stroke, sw * 0.85, cx - u * 0.20, cy - u * 0.20, cx - u * 0.16, cy + u * 0.54);
            line(rt, brush, stroke, sw * 0.85, cx + u * 0.20, cy - u * 0.20, cx + u * 0.16, cy + u * 0.54);
        }
        BuiltinIcon::Keyboard => {
            // Minimalist keyboard outline with key dots + spacebar matching guz-hero.png.
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - u * 1.02,
                    top: cy - u * 0.66,
                    right: cx + u * 1.02,
                    bottom: cy + u * 0.66,
                },
                radiusX: u * 0.22,
                radiusY: u * 0.22,
            };
            unsafe { rt.DrawRoundedRectangle(&rr, brush, sw, stroke) };
            for &kx in &[-0.64f32, -0.22, 0.22, 0.64] {
                line(
                    rt,
                    brush,
                    stroke,
                    sw * 0.9,
                    cx + u * (kx - 0.08),
                    cy - u * 0.22,
                    cx + u * (kx + 0.08),
                    cy - u * 0.22,
                );
            }
            line(rt, brush, stroke, sw * 0.9, cx - u * 0.52, cy + u * 0.24, cx + u * 0.52, cy + u * 0.24);
        }
        BuiltinIcon::Globe => {
            // Crisp globe wireframe for Language & Region items.
            let outer = D2D1_ELLIPSE {
                point: Vector2 { x: cx, y: cy },
                radiusX: u * 0.88,
                radiusY: u * 0.88,
            };
            let meridian = D2D1_ELLIPSE {
                point: Vector2 { x: cx, y: cy },
                radiusX: u * 0.42,
                radiusY: u * 0.88,
            };
            unsafe {
                rt.DrawEllipse(&outer, brush, sw, stroke);
                rt.DrawEllipse(&meridian, brush, sw * 0.85, stroke);
            }
            line(rt, brush, stroke, sw * 0.85, cx - u * 0.86, cy, cx + u * 0.86, cy);
            line(rt, brush, stroke, sw * 0.8, cx - u * 0.72, cy - u * 0.42, cx + u * 0.72, cy - u * 0.42);
            line(rt, brush, stroke, sw * 0.8, cx - u * 0.72, cy + u * 0.42, cx + u * 0.72, cy + u * 0.42);
        }
    }
}

#[inline]
fn line(
    rt: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    width: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) {
    unsafe {
        rt.DrawLine(
            Vector2 { x: x0, y: y0 },
            Vector2 { x: x1, y: y1 },
            brush,
            width,
            stroke,
        );
    }
}
