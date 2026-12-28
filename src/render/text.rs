//! DirectWrite text formats using Segoe UI Variable / Cascadia Mono with tabular numerals
//! and stack-buffered UTF-16 helpers to avoid per-frame heap allocations.

#![allow(dead_code)]

use crate::core::Color;
use crate::render::surface::to_d2d_color;
use windows::Foundation::Numerics::Vector2;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    ID2D1DeviceContext, ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
    DWRITE_TEXT_RANGE, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection,
    IDWriteInlineObject, IDWriteTextFormat, IDWriteTypography,
};
use windows::core::{BOOL, PCWSTR, Result, w};

/// Reusable DirectWrite text formats tuned for Windows 11 Mica legibility.
pub struct TextFormats {
    pub factory: IDWriteFactory,
    pub query: IDWriteTextFormat,
    pub title: IDWriteTextFormat,
    pub subtitle: IDWriteTextFormat,
    pub section: IDWriteTextFormat,
    pub badge: IDWriteTextFormat,
    pub keycap: IDWriteTextFormat,
    pub preview_title: IDWriteTextFormat,
    pub hero_value: IDWriteTextFormat,
    pub mono_hud: IDWriteTextFormat,
    pub mono_code: IDWriteTextFormat,
    pub tabular_typo: IDWriteTypography,
    _ellipsis_title: IDWriteInlineObject,
    _ellipsis_subtitle: IDWriteInlineObject,
    _ellipsis_badge: IDWriteInlineObject,
}

impl TextFormats {
    pub fn new() -> Result<Self> {
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        let mut sys_fonts: Option<IDWriteFontCollection> = None;
        unsafe {
            let _ = factory.GetSystemFontCollection(&mut sys_fonts, false);
        }

        let display_family = pick_family(
            sys_fonts.as_ref(),
            &[
                w!("Segoe UI Variable Display"),
                w!("Segoe UI Variable Text"),
                w!("Segoe UI"),
            ],
            w!("Segoe UI"),
        );
        let text_family = pick_family(
            sys_fonts.as_ref(),
            &[w!("Segoe UI Variable Text"), w!("Segoe UI")],
            w!("Segoe UI"),
        );
        let mono_family = pick_family(
            sys_fonts.as_ref(),
            &[w!("Cascadia Mono"), w!("Consolas"), w!("Courier New")],
            w!("Consolas"),
        );

        let query = create_fmt(&factory, display_family, DWRITE_FONT_WEIGHT_REGULAR, 20.5)?;
        let title = create_fmt(&factory, text_family, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.5)?;
        let subtitle = create_fmt(&factory, text_family, DWRITE_FONT_WEIGHT_REGULAR, 11.5)?;
        let section = create_fmt(&factory, text_family, DWRITE_FONT_WEIGHT_SEMI_BOLD, 10.5)?;
        let badge = create_fmt(&factory, text_family, DWRITE_FONT_WEIGHT_MEDIUM, 11.5)?;
        let keycap = create_fmt(&factory, text_family, DWRITE_FONT_WEIGHT_MEDIUM, 10.5)?;
        let preview_title = create_fmt(&factory, display_family, DWRITE_FONT_WEIGHT_SEMI_BOLD, 16.5)?;
        let hero_value = create_fmt(&factory, display_family, DWRITE_FONT_WEIGHT_BOLD, 38.0)?;
        let mono_hud = create_fmt(&factory, mono_family, DWRITE_FONT_WEIGHT_REGULAR, 10.5)?;
        let mono_code = create_fmt(&factory, mono_family, DWRITE_FONT_WEIGHT_REGULAR, 11.5)?;

        unsafe {
            let _ = keycap.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = badge.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        }

        // Attach character-level ellipsis trimming to truncated row/badge formats.
        let trim = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        let ellipsis_title = unsafe { factory.CreateEllipsisTrimmingSign(&title)? };
        let ellipsis_subtitle = unsafe { factory.CreateEllipsisTrimmingSign(&subtitle)? };
        let ellipsis_badge = unsafe { factory.CreateEllipsisTrimmingSign(&badge)? };
        unsafe {
            let _ = title.SetTrimming(&trim, &ellipsis_title);
            let _ = subtitle.SetTrimming(&trim, &ellipsis_subtitle);
            let _ = badge.SetTrimming(&trim, &ellipsis_badge);
        }

        let tabular_typo = unsafe { factory.CreateTypography()? };
        let tnum = DWRITE_FONT_FEATURE {
            nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
            parameter: 1,
        };
        unsafe {
            tabular_typo.AddFontFeature(tnum)?;
        }

        Ok(Self {
            factory,
            query,
            title,
            subtitle,
            section,
            badge,
            keycap,
            preview_title,
            hero_value,
            mono_hud,
            mono_code,
            tabular_typo,
            _ellipsis_title: ellipsis_title,
            _ellipsis_subtitle: ellipsis_subtitle,
            _ellipsis_badge: ellipsis_badge,
        })
    }

    /// Draws single-line text clipped cleanly to `rect` without heap allocations.
    #[inline]
    pub fn draw_text(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
    ) {
        self.draw_text_aligned(
            dc,
            brush,
            format,
            text,
            rect,
            color,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );
    }

    /// Draws single-line text with explicit horizontal alignment and stack UTF-16 buffer.
    pub fn draw_text_aligned(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
        align: DWRITE_TEXT_ALIGNMENT,
    ) {
        if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let mut buf = [0u16; 256];
        let len = encode_utf16_stack(text, &mut buf);
        if len == 0 {
            return;
        }
        let d2d_color = to_d2d_color(color);
        let rt: &ID2D1RenderTarget = dc;
        unsafe {
            brush.SetColor(&d2d_color);
            let _ = format.SetTextAlignment(align);
            rt.DrawText(
                &buf[..len],
                format,
                &rect,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Draws centered text (ideal for keycaps, badges, segmented pills).
    #[inline]
    pub fn draw_text_center(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
    ) {
        self.draw_text_aligned(
            dc,
            brush,
            format,
            text,
            rect,
            color,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        );
    }

    /// Draws right-aligned text (ideal for shortcuts, numeric readouts).
    #[inline]
    pub fn draw_text_right(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
    ) {
        self.draw_text_aligned(
            dc,
            brush,
            format,
            text,
            rect,
            color,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        );
    }

    /// Draws ellipsis-trimmed text using a format configured with an ellipsis trimming sign.
    #[inline]
    pub fn draw_text_ellipsis(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
    ) {
        self.draw_text(dc, brush, format, text, rect, color);
    }

    /// Draws text with OpenType tabular numerals (`tnum`) enabled (for calculator, HUD, sliders).
    pub fn draw_text_tabular(
        &self,
        dc: &ID2D1DeviceContext,
        brush: &ID2D1SolidColorBrush,
        format: &IDWriteTextFormat,
        text: &str,
        rect: D2D_RECT_F,
        color: Color,
        align: DWRITE_TEXT_ALIGNMENT,
    ) {
        if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        let mut buf = [0u16; 256];
        let len = encode_utf16_stack(text, &mut buf);
        if len == 0 {
            return;
        }
        let max_w = (rect.right - rect.left).max(1.0);
        let max_h = (rect.bottom - rect.top).max(1.0);
        let d2d_color = to_d2d_color(color);
        let rt: &ID2D1RenderTarget = dc;
        unsafe {
            brush.SetColor(&d2d_color);
            if let Ok(layout) = self.factory.CreateTextLayout(&buf[..len], format, max_w, max_h) {
                let _ = layout.SetTextAlignment(align);
                let _ = layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = layout.SetTypography(
                    &self.tabular_typo,
                    DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: len as u32,
                    },
                );
                rt.DrawTextLayout(
                    Vector2 {
                        x: rect.left,
                        y: rect.top,
                    },
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                );
            }
        }
    }

    /// Measures exact rendered advance width in DIPs using a stack UTF-16 buffer.
    pub fn measure_text_width(&self, text: &str, format: &IDWriteTextFormat) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut buf = [0u16; 256];
        let len = encode_utf16_stack(text, &mut buf);
        if len == 0 {
            return 0.0;
        }
        unsafe {
            if let Ok(layout) = self.factory.CreateTextLayout(&buf[..len], format, 4096.0, 128.0) {
                let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let mut metrics = DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    return metrics.widthIncludingTrailingWhitespace;
                }
            }
        }
        0.0
    }
}

/// Encodes UTF-8 into a fixed stack UTF-16 buffer without allocating.
#[inline]
pub fn encode_utf16_stack<const N: usize>(text: &str, out: &mut [u16; N]) -> usize {
    let mut len = 0usize;
    for ch in text.chars() {
        let needed = ch.len_utf16();
        if len + needed > N {
            break;
        }
        let mut tmp = [0u16; 2];
        let slice = ch.encode_utf16(&mut tmp);
        for &unit in slice.iter() {
            out[len] = unit;
            len += 1;
        }
    }
    len
}

fn create_fmt(
    factory: &IDWriteFactory,
    family: PCWSTR,
    weight: DWRITE_FONT_WEIGHT,
    size_dp: f32,
) -> Result<IDWriteTextFormat> {
    let fmt = unsafe {
        factory.CreateTextFormat(
            family,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size_dp,
            w!("en-US"),
        )?
    };
    unsafe {
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
    }
    Ok(fmt)
}

fn pick_family(
    collection: Option<&IDWriteFontCollection>,
    candidates: &[PCWSTR],
    fallback: PCWSTR,
) -> PCWSTR {
    let Some(coll) = collection else {
        return fallback;
    };
    for &name in candidates {
        let mut index = 0u32;
        let mut exists = BOOL(0);
        unsafe {
            if coll.FindFamilyName(name, &mut index, &mut exists).is_ok() && exists.as_bool() {
                return name;
            }
        }
    }
    fallback
}
