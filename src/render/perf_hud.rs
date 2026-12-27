//! Zero-allocation live Direct2D Performance HUD overlay with 60-bar frametime sparkline.

#![allow(dead_code)]

use crate::core::{Color, ThemeTokens};
use crate::perf::{PerfSnapshot, SPARKLINE_LEN};
use crate::render::surface::{to_d2d_color, with_alpha};
use crate::render::text::TextFormats;
use core::fmt::{self, Write as _};
use windows::Foundation::Numerics::Vector2;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ELLIPSE, D2D1_ROUNDED_RECT, ID2D1DeviceContext, ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_TRAILING;

/// Fixed-capacity stack string buffer enabling zero heap allocations inside frame ticks.
pub struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        // Only valid UTF-8 is appended via fmt::Write.
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

impl<const N: usize> fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let avail = N.saturating_sub(self.len);
        if bytes.len() <= avail {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
            Ok(())
        } else {
            // Truncate cleanly on a UTF-8 char boundary.
            let mut end = avail;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            if end > 0 {
                self.buf[self.len..self.len + end].copy_from_slice(&bytes[..end]);
                self.len += end;
            }
            Err(fmt::Error)
        }
    }
}

/// Renders the compact corner Perf HUD below the search bar using zero heap allocations.
pub fn draw_perf_hud(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    perf: &PerfSnapshot,
    sparkline: &[f32; SPARKLINE_LEN],
    width_dp: f32,
    height_dp: f32,
) {
    let compact = height_dp < 190.0;
    let rt: &ID2D1RenderTarget = dc;
    let bg = if tokens.is_dark {
        Color::rgba(13, 17, 25, 0.90)
    } else {
        Color::rgba(248, 250, 252, 0.94)
    };
    let border = if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.14)
    } else {
        Color::rgba(15, 23, 42, 0.14)
    };
    let fps_color = if perf.avg_frame_ms <= 8.5 {
        tokens.success
    } else if perf.avg_frame_ms <= 16.8 {
        tokens.warning
    } else {
        tokens.danger
    };

    // Compact mode: sleek inline pill tucked on the right side of the category strip (zero overlap).
    if compact {
        let mut line = StackBuf::<64>::new();
        let _ = write!(
            line,
            "{:.0} fps · {:.1} MB · {:.1}%",
            perf.fps.min(9999.0),
            perf.working_set_mb,
            perf.cpu_percent
        );
        let pill_w = (formats.measure_text_width(line.as_str(), &formats.mono_hud) + 28.0)
            .clamp(120.0, (width_dp - 320.0).max(120.0));
        let pill_h = 22.0;
        let px = (width_dp - pill_w - 14.0).max(12.0);
        let py = 58.0 + 8.0; // aligned inside the 38 dp category pill strip below SEARCH_BAR_H
        let pill_rect = D2D_RECT_F {
            left: px,
            top: py,
            right: px + pill_w,
            bottom: py + pill_h,
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: pill_rect,
            radiusX: 11.0,
            radiusY: 11.0,
        };
        let bg_c = to_d2d_color(bg);
        let border_c = to_d2d_color(border);
        let dot_c = to_d2d_color(fps_color);
        let dot = D2D1_ELLIPSE {
            point: Vector2 {
                x: px + 10.0,
                y: py + pill_h * 0.5,
            },
            radiusX: 3.0,
            radiusY: 3.0,
        };
        unsafe {
            brush.SetColor(&bg_c);
            rt.FillRoundedRectangle(&rr, brush);
            brush.SetColor(&border_c);
            rt.DrawRoundedRectangle(&rr, brush, 0.75, None);
            brush.SetColor(&dot_c);
            rt.FillEllipse(&dot, brush);
        }
        formats.draw_text(
            dc,
            brush,
            &formats.mono_hud,
            line.as_str(),
            D2D_RECT_F {
                left: px + 18.0,
                top: py,
                right: px + pill_w - 8.0,
                bottom: py + pill_h,
            },
            tokens.text_secondary,
        );
        return;
    }

    let hud_w = 236.0f32.min((width_dp - 28.0).max(160.0));
    let hud_h = 114.0;
    let x = (width_dp - hud_w - 14.0).max(12.0);
    let y = 66.0;
    let rect = D2D_RECT_F {
        left: x,
        top: y,
        right: x + hud_w,
        bottom: y + hud_h,
    };

    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: 10.0,
        radiusY: 10.0,
    };
    let bg_c = to_d2d_color(bg);
    let border_c = to_d2d_color(border);
    unsafe {
        brush.SetColor(&bg_c);
        rt.FillRoundedRectangle(&rr, brush);
        brush.SetColor(&border_c);
        rt.DrawRoundedRectangle(&rr, brush, 1.0, None);
    }

    let pad = 10.0;
    let inner_l = x + pad;
    let inner_r = x + hud_w - pad;

    // Row 1: status dot + FPS + target Hz.
    let dot = D2D1_ELLIPSE {
        point: Vector2 {
            x: inner_l + 3.5,
            y: y + 14.0,
        },
        radiusX: 3.2,
        radiusY: 3.2,
    };
    let dot_c = to_d2d_color(fps_color);
    unsafe {
        brush.SetColor(&dot_c);
        rt.FillEllipse(&dot, brush);
    }

    let mut line = StackBuf::<64>::new();
    let _ = write!(line, "{:.0} FPS", perf.fps.min(999.0));
    formats.draw_text_tabular(
        dc,
        brush,
        &formats.mono_hud,
        line.as_str(),
        D2D_RECT_F {
            left: inner_l + 11.0,
            top: y + 6.0,
            right: inner_r - 68.0,
            bottom: y + 22.0,
        },
        tokens.text_primary,
        windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_LEADING,
    );

    line.clear();
    let _ = write!(line, "{:.0} Hz", perf.target_hz);
    formats.draw_text_tabular(
        dc,
        brush,
        &formats.mono_hud,
        line.as_str(),
        D2D_RECT_F {
            left: inner_r - 66.0,
            top: y + 6.0,
            right: inner_r,
            bottom: y + 22.0,
        },
        tokens.accent,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
    );

    let spark_top;
    let spark_bottom;

    if compact {
        line.clear();
        let _ = write!(
            line,
            "{:.1}/{:.1}ms {:.1}MB Q{:.0}u",
            perf.avg_frame_ms, perf.p95_ms, perf.working_set_mb, perf.query_us
        );
        formats.draw_text(
            dc,
            brush,
            &formats.mono_hud,
            line.as_str(),
            D2D_RECT_F {
                left: inner_l,
                top: y + 22.0,
                right: inner_r,
                bottom: y + 36.0,
            },
            tokens.text_secondary,
        );
        spark_top = y + 40.0;
        spark_bottom = y + hud_h - 8.0;
    } else {
        // Row 2: avg / p95 / p99 ms
        line.clear();
        let _ = write!(
            line,
            "avg {:.1}  p95 {:.1}  p99 {:.1} ms",
            perf.avg_frame_ms, perf.p95_ms, perf.p99_ms
        );
        formats.draw_text(
            dc,
            brush,
            &formats.mono_hud,
            line.as_str(),
            D2D_RECT_F {
                left: inner_l,
                top: y + 23.0,
                right: inner_r,
                bottom: y + 37.0,
            },
            tokens.text_secondary,
        );

        // Row 3: RAM WS / Priv MB + CPU %
        line.clear();
        let _ = write!(
            line,
            "RAM {:.1}/{:.1} MB   CPU {:.1}%",
            perf.working_set_mb, perf.private_mb, perf.cpu_percent
        );
        formats.draw_text(
            dc,
            brush,
            &formats.mono_hud,
            line.as_str(),
            D2D_RECT_F {
                left: inner_l,
                top: y + 37.0,
                right: inner_r,
                bottom: y + 51.0,
            },
            tokens.text_secondary,
        );

        // Row 4: Query µs + Wake ms + Jank count
        line.clear();
        let _ = write!(
            line,
            "Q {:.0}us  W {:.1}ms  Jank {}",
            perf.query_us, perf.wake_to_frame_ms, perf.jank_frames
        );
        formats.draw_text(
            dc,
            brush,
            &formats.mono_hud,
            line.as_str(),
            D2D_RECT_F {
                left: inner_l,
                top: y + 51.0,
                right: inner_r,
                bottom: y + 66.0,
            },
            if perf.jank_frames == 0 {
                tokens.text_muted
            } else {
                tokens.warning
            },
        );

        spark_top = y + 72.0;
        spark_bottom = y + hud_h - 10.0;
    }

    // Real-time 60-bar frametime sparkline (max scale = 24 ms).
    let spark_h = (spark_bottom - spark_top).max(16.0);
    let chart_rect = D2D_RECT_F {
        left: inner_l,
        top: spark_top,
        right: inner_r,
        bottom: spark_bottom,
    };
    let chart_bg = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.04)
    } else {
        Color::rgba(15, 23, 42, 0.04)
    });
    let chart_rr = D2D1_ROUNDED_RECT {
        rect: chart_rect,
        radiusX: 4.0,
        radiusY: 4.0,
    };
    unsafe {
        brush.SetColor(&chart_bg);
        rt.FillRoundedRectangle(&chart_rr, brush);
    }

    // Subtle 8.33 ms (120 Hz) and 16.67 ms (60 Hz) budget guide lines.
    const MAX_MS: f32 = 24.0;
    let guide_c = to_d2d_color(with_alpha(tokens.text_muted, 0.28));
    unsafe {
        brush.SetColor(&guide_c);
        for &target_ms in &[8.33f32, 16.67f32] {
            let gy = spark_bottom - (target_ms / MAX_MS) * spark_h;
            rt.DrawLine(
                Vector2 { x: inner_l, y: gy },
                Vector2 { x: inner_r, y: gy },
                brush,
                0.75,
                None,
            );
        }
    }

    let inner_w = inner_r - inner_l - 4.0;
    let slot_w = inner_w / (SPARKLINE_LEN as f32);
    let bar_w = (slot_w - 0.8).max(1.0);
    let green_c = to_d2d_color(tokens.success);
    let amber_c = to_d2d_color(tokens.warning);
    let red_c = to_d2d_color(tokens.danger);

    for (i, &ms) in sparkline.iter().enumerate() {
        if ms <= 0.01 {
            continue;
        }
        let frac = (ms / MAX_MS).clamp(0.06, 1.0);
        let bh = frac * (spark_h - 2.0);
        let bx = inner_l + 2.0 + (i as f32) * slot_w;
        let bar = D2D_RECT_F {
            left: bx,
            top: spark_bottom - 1.0 - bh,
            right: bx + bar_w,
            bottom: spark_bottom - 1.0,
        };
        let c = if ms <= 8.33 {
            &green_c
        } else if ms <= 16.67 {
            &amber_c
        } else {
            &red_c
        };
        unsafe {
            brush.SetColor(c);
            rt.FillRectangle(&bar, brush);
        }
    }
}
