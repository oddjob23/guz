//! Windows 11 Mica Direct2D UI components matching Guz's visual language.
//!
//! Layout constants are shared with `HitLayout` so rendering and mouse hit-testing
//! always stay pixel-identical without duplicating math.

#![allow(dead_code)]

use crate::animate::AnimationState;
use crate::core::{
    ActionKind, Category, Color, InlineControl, LayoutOption, ResultItem, ThemeTokens, UiMode,
    UiState,
};
use crate::render::HitLayout;
use crate::render::icon_atlas::{IconAtlas, draw_builtin_icon, draw_builtin_icon_styled};
use crate::render::surface::{to_d2d_color, with_alpha};
use crate::render::text::TextFormats;
use core::fmt::{self, Write as _};

/// Fixed-capacity stack string buffer enabling zero heap allocations inside frame ticks.
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    #[inline]
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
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
use windows::Foundation::Numerics::{Matrix3x2, Vector2};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ELLIPSE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
    ID2D1LinearGradientBrush, ID2D1PathGeometry, ID2D1RenderTarget, ID2D1SolidColorBrush,
    ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

/// Matches Windows 11 `DWMWCP_ROUND` (`8 dp`) so DWM Mica glass and the Direct2D specular
/// card border align pixel-for-pixel with zero outer sharp corners.
pub const CARD_RADIUS: f32 = 8.0;
pub const SEARCH_BAR_H: f32 = 58.0;
pub const PILL_STRIP_H: f32 = 42.0;
pub const ROW_H: f32 = 52.0;
pub const FOOTER_H: f32 = 38.0;
pub const OUTER_PAD: f32 = 14.0;
pub const LIST_RATIO: f32 = 0.56;

const DEFAULT_SNAP_LAYOUTS: [LayoutOption; 4] = [
    LayoutOption {
        id: "split_50_50",
        label: "50/50",
        panes: &[(0.0, 0.0, 0.5, 1.0), (0.5, 0.0, 0.5, 1.0)],
    },
    LayoutOption {
        id: "cols_3",
        label: "3-Col",
        panes: &[
            (0.0, 0.0, 0.333, 1.0),
            (0.333, 0.0, 0.334, 1.0),
            (0.667, 0.0, 0.333, 1.0),
        ],
    },
    LayoutOption {
        id: "focus_70_30",
        label: "70/30",
        panes: &[(0.0, 0.0, 0.7, 1.0), (0.7, 0.0, 0.3, 1.0)],
    },
    LayoutOption {
        id: "grid_2x2",
        label: "2×2",
        panes: &[
            (0.0, 0.0, 0.5, 0.5),
            (0.5, 0.0, 0.5, 0.5),
            (0.0, 0.5, 0.5, 0.5),
            (0.5, 0.5, 0.5, 0.5),
        ],
    },
];

/// Computes the exact horizontal `(x, w)` rect for a category pill in `Category::PILLS`.
pub fn compute_category_pill_rect(
    formats: &TextFormats,
    target: Category,
    width_dp: f32,
) -> (f32, f32) {
    let mut x = OUTER_PAD + 2.0;
    let max_r = width_dp - OUTER_PAD;
    for (i, cat) in Category::PILLS.iter().enumerate() {
        let pill_w = formats.pill_widths[i];
        if *cat == target {
            return (x, pill_w);
        }
        x += pill_w + 8.0;
        if x > max_r {
            break;
        }
    }
    (OUTER_PAD + 2.0, formats.pill_widths[0])
}

/// Computes list origin Y (relative to card top) for the current mode.
#[inline]
pub const fn list_top_dp(mode: UiMode) -> f32 {
    match mode {
        UiMode::Compact => SEARCH_BAR_H,
        _ => SEARCH_BAR_H + PILL_STRIP_H + 4.0,
    }
}

/// Computes how many full 52 dp rows fit inside `card_h_dp`.
#[inline]
pub fn visible_row_count(mode: UiMode, card_h_dp: f32) -> usize {
    let top = list_top_dp(mode);
    let bottom = (card_h_dp - FOOTER_H - 8.0).max(top);
    ((bottom - top) / ROW_H).floor().max(1.0) as usize
}

/// Draws the outer rounded translucent card fill and 1 px vertical specular border.
pub fn draw_card_shell(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    border_brush: &ID2D1LinearGradientBrush,
    tokens: &ThemeTokens,
    width_dp: f32,
    height_dp: f32,
) {
    let rt: &ID2D1RenderTarget = dc;
    let rect = D2D_RECT_F {
        left: 0.5,
        top: 0.5,
        right: (width_dp - 0.5).max(2.0),
        bottom: (height_dp - 0.5).max(2.0),
    };
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: CARD_RADIUS,
        radiusY: CARD_RADIUS,
    };

    let fill_c = to_d2d_color(tokens.glass_tint);
    unsafe {
        brush.SetColor(&fill_c);
        rt.FillRoundedRectangle(&rr, brush);
        rt.DrawRoundedRectangle(&rr, border_brush, 1.0, None);
    }

    // Subtle top specular inner sheen for unmistakable glass depth.
    let sheen_c = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.06)
    } else {
        Color::rgba(255, 255, 255, 0.45)
    });
    unsafe {
        brush.SetColor(&sheen_c);
        rt.DrawLine(
            Vector2 {
                x: CARD_RADIUS,
                y: 1.5,
            },
            Vector2 {
                x: (width_dp - CARD_RADIUS).max(CARD_RADIUS),
                y: 1.5,
            },
            brush,
            1.0,
            None,
        );
    }
}

/// Draws Guz's signature 4-point sparkle logo with companion micro-sparkles.
fn draw_guz_sparkle(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    sparkle: &ID2D1PathGeometry,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Color,
) {
    let rt: &ID2D1RenderTarget = dc;
    let main_c = to_d2d_color(color);
    let sub_c = to_d2d_color(with_alpha(color, 0.80));

    let draw_star = |x: f32, y: f32, r: f32, c: &windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F| {
        let m = Matrix3x2 {
            m11: r,
            m12: 0.0,
            m21: 0.0,
            m22: r,
            m31: x,
            m32: y,
        };
        unsafe {
            dc.SetTransform(&m);
            brush.SetColor(c);
            rt.FillGeometry(sparkle, brush, None);
        }
    };

    draw_star(cx, cy, radius, &main_c);
    draw_star(cx + radius * 0.92, cy - radius * 0.72, radius * 0.34, &sub_c);
    draw_star(cx + radius * 0.84, cy + radius * 0.76, radius * 0.28, &sub_c);

    unsafe {
        dc.SetTransform(&Matrix3x2::identity());
    }
}

/// Draws the top search bar with Guz sparkle logo, query text, caret, and hotkey pill.
#[allow(clippy::too_many_arguments)]
pub fn draw_search_bar(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    _stroke: &ID2D1StrokeStyle,
    sparkle: &ID2D1PathGeometry,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    width_dp: f32,
    show_divider: bool,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let bar_rect = D2D_RECT_F {
        left: 0.0,
        top: 0.0,
        right: width_dp,
        bottom: SEARCH_BAR_H,
    };
    hit.search_bar = bar_rect;

    // Signature Guz 4-point sparkle logo in active Windows accent color.
    draw_guz_sparkle(
        dc,
        brush,
        sparkle,
        26.5,
        SEARCH_BAR_H * 0.5,
        9.5,
        tokens.accent,
    );

    // Right-side hotkey badge (`Alt + Space`, or `Ctrl + ,` in Settings).
    let mut right_edge = width_dp - 16.0;
    let pill_h = 24.0;
    let pill_y = (SEARCH_BAR_H - pill_h) * 0.5;

    let badge_lbl = if state.mode == UiMode::Settings {
        "Ctrl + ,"
    } else if state.hotkey_label.is_empty() {
        "Alt + Space"
    } else {
        state.hotkey_label.as_str()
    };
    let qw = (formats.measure_text_width(badge_lbl, &formats.keycap) + 18.0).max(58.0);
    let q_rect = D2D_RECT_F {
        left: right_edge - qw,
        top: pill_y,
        right: right_edge,
        bottom: pill_y + pill_h,
    };
    draw_pill(
        dc,
        brush,
        formats,
        q_rect,
        badge_lbl,
        tokens.keycap_fill,
        tokens.keycap_border,
        tokens.text_secondary,
        6.0,
    );
    right_edge = q_rect.left - 10.0;

    // Query text or subtle placeholder.
    let text_rect = D2D_RECT_F {
        left: 52.0,
        top: 6.0,
        right: (right_edge - 4.0).max(80.0),
        bottom: SEARCH_BAR_H - 6.0,
    };

    let max_text_w = (text_rect.right - text_rect.left).max(0.0);
    let caret_byte = clamp_char_boundary(&state.query, state.caret);
    let anchor_byte = clamp_char_boundary(&state.query, state.selection_anchor);
    let has_selection = !state.query.is_empty() && anchor_byte != caret_byte;

    if has_selection {
        let (sel_start, sel_end) = if anchor_byte < caret_byte {
            (anchor_byte, caret_byte)
        } else {
            (caret_byte, anchor_byte)
        };
        let x0 = text_rect.left
            + formats
                .measure_text_width(&state.query[..sel_start], &formats.query)
                .min(max_text_w);
        let x1 = text_rect.left
            + formats
                .measure_text_width(&state.query[..sel_end], &formats.query)
                .min(max_text_w);
        let sel_rect = D2D_RECT_F {
            left: (x0 - 1.5).max(text_rect.left - 1.5),
            top: SEARCH_BAR_H * 0.5 - 13.5,
            right: (x1 + 1.5).min(text_rect.right + 1.5),
            bottom: SEARCH_BAR_H * 0.5 + 13.5,
        };
        let sel_alpha = if tokens.is_dark { 0.34 } else { 0.24 };
        let sel_rr = D2D1_ROUNDED_RECT {
            rect: sel_rect,
            radiusX: 4.0,
            radiusY: 4.0,
        };
        let sel_c = to_d2d_color(with_alpha(tokens.accent, sel_alpha));
        unsafe {
            brush.SetColor(&sel_c);
            rt.FillRoundedRectangle(&sel_rr, brush);
        }
    }

    if state.query.is_empty() {
        let placeholder = match state.mode {
            UiMode::MonitorControl => "Monitor & window layout commands...",
            UiMode::Clipboard => "Filter clipboard history...",
            UiMode::Settings => "Search plugins and preferences...",
            _ => "Search apps, files, math, clipboard, commands...",
        };
        formats.draw_text(
            dc,
            brush,
            &formats.query,
            placeholder,
            text_rect,
            tokens.text_muted,
        );
    } else {
        formats.draw_text(
            dc,
            brush,
            &formats.query,
            &state.query,
            text_rect,
            tokens.text_primary,
        );

        // Inline ghost-text autofill right after the caret when cursor is at the end of input.
        if !has_selection
            && caret_byte == state.query.len()
            && !state.ghost_suggestion.is_empty()
        {
            let typed_w = formats.measure_text_width(&state.query, &formats.query);
            let ghost_left = text_rect.left + typed_w;
            if ghost_left + 10.0 < text_rect.right {
                formats.draw_text(
                    dc,
                    brush,
                    &formats.query,
                    &state.ghost_suggestion,
                    D2D_RECT_F {
                        left: ghost_left,
                        top: text_rect.top,
                        right: text_rect.right,
                        bottom: text_rect.bottom,
                    },
                    with_alpha(tokens.text_muted, 0.56),
                );
            }
        }
    }

    // Crisp solid accent caret aligned to the exact UTF-8 caret byte offset.
    if !has_selection && state.caret_visible {
        let caret_x = text_rect.left
            + formats
                .measure_text_width(&state.query[..caret_byte], &formats.query)
                .min(max_text_w);
        let caret_rect = D2D_RECT_F {
            left: caret_x,
            top: SEARCH_BAR_H * 0.5 - 12.0,
            right: caret_x + 2.0,
            bottom: SEARCH_BAR_H * 0.5 + 12.0,
        };
        let caret_c = to_d2d_color(tokens.accent);
        unsafe {
            brush.SetColor(&caret_c);
            rt.FillRectangle(&caret_rect, brush);
        }
    }

    if show_divider {
        draw_divider(rt, brush, 0.0, width_dp, SEARCH_BAR_H, tokens.divider);
    }
}

/// Draws the sliding category pill strip below the search bar.
pub fn draw_category_strip(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    active: Category,
    anim: &AnimationState,
    width_dp: f32,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let strip_top = SEARCH_BAR_H;
    let pill_h = 26.0;
    let pill_y = strip_top + (PILL_STRIP_H - pill_h) * 0.5;
    let pill_r = pill_h * 0.5;

    // Draw subtle capsule outlines for all pills first so inactive pills read as distinct chips.
    let mut x = OUTER_PAD + 2.0;
    let max_r = width_dp - OUTER_PAD;
    let mut pill_rects: [(Category, D2D_RECT_F); 7] = [(Category::All, D2D_RECT_F::default()); 7];
    let mut count = 0usize;
    let inactive_bg = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.05)
    } else {
        Color::rgba(255, 255, 255, 0.55)
    });
    let inactive_bd = to_d2d_color(tokens.keycap_border);

    for (i, cat) in Category::PILLS.iter().enumerate() {
        let cat = *cat;
        let pill_w = formats.pill_widths[i];
        if x + pill_w > max_r {
            break;
        }
        let rect = D2D_RECT_F {
            left: x,
            top: pill_y,
            right: x + pill_w,
            bottom: pill_y + pill_h,
        };
        hit.category_pills.push((cat, rect));
        pill_rects[count] = (cat, rect);
        count += 1;

        if cat != active {
            let rr = D2D1_ROUNDED_RECT {
                rect,
                radiusX: pill_r,
                radiusY: pill_r,
            };
            unsafe {
                brush.SetColor(&inactive_bg);
                rt.FillRoundedRectangle(&rr, brush);
                brush.SetColor(&inactive_bd);
                rt.DrawRoundedRectangle(&rr, brush, 0.8, None);
            }
        }
        x += pill_w + 8.0;
    }

    // Spring-gliding solid accent active capsule.
    let active_rect = D2D_RECT_F {
        left: anim.category_x.value,
        top: pill_y,
        right: anim.category_x.value + anim.category_w.value.max(36.0),
        bottom: pill_y + pill_h,
    };
    let active_rr = D2D1_ROUNDED_RECT {
        rect: active_rect,
        radiusX: pill_r,
        radiusY: pill_r,
    };
    let active_bg = to_d2d_color(tokens.accent);
    let active_border = to_d2d_color(with_alpha(tokens.on_accent(), 0.22));
    unsafe {
        brush.SetColor(&active_bg);
        rt.FillRoundedRectangle(&active_rr, brush);
        brush.SetColor(&active_border);
        rt.DrawRoundedRectangle(&active_rr, brush, 0.8, None);
    }

    let on_acc = tokens.on_accent();
    for &(cat, rect) in &pill_rects[..count] {
        let fg = if cat == active {
            on_acc
        } else {
            tokens.text_secondary
        };
        formats.draw_text_center(dc, brush, &formats.badge, cat.label(), rect, fg);
    }

    draw_divider(rt, brush, 0.0, width_dp, strip_top + PILL_STRIP_H, tokens.divider);
}

/// Renders the standard dual-pane search/clipboard view (`Search` or `Clipboard`).
pub fn draw_search_body(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    atlas: &IconAtlas,
    tokens: &ThemeTokens,
    state: &UiState,
    anim: &AnimationState,
    width_dp: f32,
    card_h_dp: f32,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let content_top = list_top_dp(state.mode) + 6.0;
    let content_bottom = (card_h_dp - FOOTER_H - 12.0).max(content_top + 40.0);
    let split_x = ((width_dp - OUTER_PAD * 2.0) * LIST_RATIO).round() + OUTER_PAD;

    // Subtle vertical hairline divider between result list and right preview card.
    let vdiv_c = to_d2d_color(tokens.divider);
    unsafe {
        brush.SetColor(&vdiv_c);
        rt.DrawLine(
            Vector2 {
                x: split_x,
                y: SEARCH_BAR_H + PILL_STRIP_H,
            },
            Vector2 {
                x: split_x,
                y: card_h_dp - FOOTER_H,
            },
            brush,
            1.0,
            None,
        );
    }

    let list_rect = D2D_RECT_F {
        left: OUTER_PAD,
        top: content_top,
        right: split_x - 10.0,
        bottom: content_bottom,
    };
    let preview_rect = D2D_RECT_F {
        left: split_x + 12.0,
        top: content_top + 2.0,
        right: width_dp - OUTER_PAD,
        bottom: content_bottom - 2.0,
    };

    draw_result_list(
        dc,
        brush,
        stroke,
        formats,
        atlas,
        tokens,
        state,
        anim,
        list_rect,
        state.mode == UiMode::ActionDrawer,
        hit,
    );

    if let Some(selected) = state.results.get(state.selected_index) {
        let preview_alpha = anim.preview_opacity.value.clamp(0.0, 1.0);
        if state.mode == UiMode::ActionDrawer {
            draw_action_drawer(
                dc,
                brush,
                stroke,
                formats,
                tokens,
                selected,
                state.selected_action,
                state.hold_action_progress,
                preview_rect,
                hit,
            );
        } else {
            draw_preview_pane(
                dc,
                brush,
                stroke,
                formats,
                atlas,
                tokens,
                selected,
                preview_rect,
                preview_alpha,
                hit,
            );
        }
    } else {
        draw_empty_preview(dc, brush, stroke, formats, tokens, preview_rect);
    }
}

/// Draws the virtualized left result list with spring-gliding selection pill.
#[allow(clippy::too_many_arguments)]
fn draw_result_list(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    atlas: &IconAtlas,
    tokens: &ThemeTokens,
    state: &UiState,
    anim: &AnimationState,
    rect: D2D_RECT_F,
    dimmed: bool,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let alpha_mul = if dimmed { 0.72 } else { 1.0 };

    if state.results.is_empty() {
        formats.draw_text_center(
            dc,
            brush,
            &formats.subtitle,
            "No matching items",
            rect,
            tokens.text_muted,
        );
        return;
    }

    let visible = ((rect.bottom - rect.top) / ROW_H).floor().max(1.0) as usize;
    let start = state.scroll_offset.min(state.results.len().saturating_sub(1));
    let end = (start + visible).min(state.results.len());
    let has_scrollbar = state.results.len() > visible;
    let row_right = if has_scrollbar {
        rect.right - 7.0
    } else {
        rect.right
    };

    unsafe {
        dc.PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    }

    // Spring-gliding selection highlight pill + 2.5 px left accent bar.
    if state.selected_index >= start && state.selected_index < end {
        let sel_top = rect.top + anim.selection_y.value;
        let sel_rect = D2D_RECT_F {
            left: rect.left,
            top: sel_top + 2.0,
            right: row_right,
            bottom: sel_top + ROW_H - 2.0,
        };
        let sel_rr = D2D1_ROUNDED_RECT {
            rect: sel_rect,
            radiusX: 10.0,
            radiusY: 10.0,
        };
        let fill_c = to_d2d_color(with_alpha(
            tokens.selection_fill,
            tokens.selection_fill.a * alpha_mul,
        ));
        let edge_c = to_d2d_color(with_alpha(tokens.accent, 0.22 * alpha_mul));
        unsafe {
            brush.SetColor(&fill_c);
            rt.FillRoundedRectangle(&sel_rr, brush);
            brush.SetColor(&edge_c);
            rt.DrawRoundedRectangle(&sel_rr, brush, 0.75, None);
        }

        // Crisp 3 px vertical accent bar on the left edge of the active row.
        let bar_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: sel_rect.left + 1.5,
                top: sel_rect.top + 8.0,
                right: sel_rect.left + 4.5,
                bottom: sel_rect.bottom - 8.0,
            },
            radiusX: 1.5,
            radiusY: 1.5,
        };
        let acc_c = to_d2d_color(with_alpha(tokens.accent, alpha_mul));
        unsafe {
            brush.SetColor(&acc_c);
            rt.FillRoundedRectangle(&bar_rr, brush);
        }
    }

    for (slot, idx) in (start..end).enumerate() {
        let item = &state.results[idx];
        let is_selected = idx == state.selected_index;
        let ry = rect.top + (slot as f32) * ROW_H;
        let row_rect = D2D_RECT_F {
            left: rect.left,
            top: ry,
            right: row_right,
            bottom: ry + ROW_H,
        };
        hit.result_rows.push((idx, row_rect));

        let icon_rect = D2D_RECT_F {
            left: row_rect.left + 11.0,
            top: ry + (ROW_H - 32.0) * 0.5,
            right: row_rect.left + 43.0,
            bottom: ry + (ROW_H + 32.0) * 0.5,
        };
        atlas.draw_icon(dc, brush, stroke, &item.icon, icon_rect, tokens);

        // Right-aligned optional badge or shortcut hint.
        let mut text_right = row_rect.right - 10.0;
        if let Some(badge) = item.badge.as_deref() {
            if !badge.is_empty() {
                let bw = (formats.measure_text_width(badge, &formats.badge) + 14.0).clamp(32.0, 108.0);
                let b_rect = D2D_RECT_F {
                    left: text_right - bw,
                    top: ry + (ROW_H - 20.0) * 0.5,
                    right: text_right,
                    bottom: ry + (ROW_H + 20.0) * 0.5,
                };
                draw_pill(
                    dc,
                    brush,
                    formats,
                    b_rect,
                    badge,
                    if is_selected {
                        tokens.accent_soft
                    } else {
                        tokens.keycap_fill
                    },
                    if is_selected {
                        with_alpha(tokens.accent, 0.30)
                    } else {
                        tokens.keycap_border
                    },
                    if is_selected {
                        tokens.accent
                    } else {
                        tokens.text_muted
                    },
                    6.0,
                );
                text_right = b_rect.left - 8.0;
            }
        } else if is_selected {
            if let Some(hint) = item.shortcut_hint {
                let kw = (formats.measure_text_width(hint, &formats.keycap) + 12.0).max(24.0);
                let k_rect = D2D_RECT_F {
                    left: text_right - kw,
                    top: ry + (ROW_H - 20.0) * 0.5,
                    right: text_right,
                    bottom: ry + (ROW_H + 20.0) * 0.5,
                };
                draw_keycap(dc, brush, formats, k_rect, hint, tokens);
                text_right = k_rect.left - 8.0;
            }
        }

        let text_left = icon_rect.right + 11.0;
        let title_rect = D2D_RECT_F {
            left: text_left,
            top: ry + 7.0,
            right: text_right.max(text_left + 16.0),
            bottom: ry + 27.0,
        };
        let sub_rect = D2D_RECT_F {
            left: text_left,
            top: ry + 26.0,
            right: text_right.max(text_left + 16.0),
            bottom: ry + 44.0,
        };

        formats.draw_text_ellipsis(
            dc,
            brush,
            &formats.title,
            &item.title,
            title_rect,
            with_alpha(tokens.text_primary, alpha_mul),
        );
        formats.draw_text_ellipsis(
            dc,
            brush,
            &formats.subtitle,
            &item.subtitle,
            sub_rect,
            with_alpha(tokens.text_secondary, alpha_mul),
        );
    }

    // Subtle overlay scrollbar thumb when list overflows viewport.
    if has_scrollbar {
        let track_h = (rect.bottom - rect.top - 8.0).max(16.0);
        let frac = (visible as f32 / state.results.len() as f32).clamp(0.12, 1.0);
        let thumb_h = (track_h * frac).max(24.0);
        let max_scroll = (state.results.len() - visible).max(1) as f32;
        let t = (start as f32 / max_scroll).clamp(0.0, 1.0);
        let ty = rect.top + 4.0 + (track_h - thumb_h) * t;
        let thumb = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: rect.right - 3.5,
                top: ty,
                right: rect.right - 0.5,
                bottom: ty + thumb_h,
            },
            radiusX: 1.5,
            radiusY: 1.5,
        };
        let thumb_c = to_d2d_color(with_alpha(tokens.text_muted, 0.36));
        unsafe {
            brush.SetColor(&thumb_c);
            rt.FillRoundedRectangle(&thumb, brush);
        }
    }

    unsafe {
        dc.PopAxisAlignedClip();
    }
}

/// Draws the right-hand elevated contextual preview card supporting all `InlineControl` variants.
#[allow(clippy::too_many_arguments)]
fn draw_preview_pane(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    atlas: &IconAtlas,
    tokens: &ThemeTokens,
    item: &ResultItem,
    rect: D2D_RECT_F,
    alpha: f32,
    hit: &mut HitLayout,
) {
    draw_elevated_card(dc, brush, rect, 12.0, tokens);
    let inner = inset_rect(rect, 16.0, 14.0);

    match &item.inline_control {
        Some(InlineControl::CalcHero {
            expression,
            value,
            badge,
            secondary,
        }) => {
            let cx = (inner.left + inner.right) * 0.5;
            formats.draw_text_center(
                dc,
                brush,
                &formats.subtitle,
                expression,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 32.0,
                    right: inner.right,
                    bottom: inner.top + 52.0,
                },
                with_alpha(tokens.text_secondary, alpha),
            );
            formats.draw_text_tabular(
                dc,
                brush,
                &formats.hero_value,
                value,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 60.0,
                    right: inner.right,
                    bottom: inner.top + 116.0,
                },
                with_alpha(tokens.text_primary, alpha),
                windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_CENTER,
            );
            if let Some(b) = badge.as_deref() {
                let bw = (formats.measure_text_width(b, &formats.badge) + 24.0).clamp(64.0, 176.0);
                draw_pill(
                    dc,
                    brush,
                    formats,
                    D2D_RECT_F {
                        left: cx - bw * 0.5,
                        top: inner.top + 124.0,
                        right: cx + bw * 0.5,
                        bottom: inner.top + 148.0,
                    },
                    b,
                    tokens.accent_soft,
                    with_alpha(tokens.accent, 0.36),
                    with_alpha(tokens.accent, alpha),
                    12.0,
                );
            }
            if let Some(sec) = secondary.as_deref() {
                formats.draw_text_center(
                    dc,
                    brush,
                    &formats.mono_code,
                    sec,
                    D2D_RECT_F {
                        left: inner.left,
                        top: inner.top + 162.0,
                        right: inner.right,
                        bottom: inner.top + 186.0,
                    },
                    with_alpha(tokens.text_secondary, alpha),
                );
            }
            let cta_lbl = "↵ Copy Result";
            let cta_w = (formats.measure_text_width(cta_lbl, &formats.badge) + 28.0).clamp(112.0, 168.0);
            let cta_top = (inner.bottom - 44.0).max(inner.top + 198.0);
            let cta_rect = D2D_RECT_F {
                left: cx - cta_w * 0.5,
                top: cta_top,
                right: cx + cta_w * 0.5,
                bottom: (cta_top + 32.0).min(inner.bottom - 4.0),
            };
            draw_pill(
                dc,
                brush,
                formats,
                cta_rect,
                cta_lbl,
                tokens.keycap_fill,
                tokens.keycap_border,
                with_alpha(tokens.text_primary, alpha),
                8.0,
            );
            hit.preview_cta = Some(cta_rect);
        }
        Some(InlineControl::Slider {
            min,
            max,
            value,
            step: _,
            unit,
        }) => {
            formats.draw_text(
                dc,
                brush,
                &formats.section,
                "INLINE ADJUSTMENT",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top,
                    right: inner.right,
                    bottom: inner.top + 18.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.title,
                &item.title,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 24.0,
                    right: inner.right,
                    bottom: inner.top + 48.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );
            let mut vbuf = StackBuf::<32>::new();
            let _ = write!(vbuf, "{value}{unit}");
            formats.draw_text_tabular(
                dc,
                brush,
                &formats.hero_value,
                vbuf.as_str(),
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 56.0,
                    right: inner.right,
                    bottom: inner.top + 96.0,
                },
                with_alpha(tokens.accent, alpha),
                DWRITE_TEXT_ALIGNMENT_LEADING,
            );
            let track_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 108.0,
                right: inner.right,
                bottom: inner.top + 132.0,
            };
            let norm = if max > min {
                (*value - *min) as f32 / (*max - *min) as f32
            } else {
                0.0
            };
            draw_slider_track(dc, brush, track_rect, norm, tokens);
            hit.active_slider = Some(track_rect);

            formats.draw_text(
                dc,
                brush,
                &formats.subtitle,
                "Use ← / → or drag slider",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 140.0,
                    right: inner.right,
                    bottom: inner.top + 160.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );
            draw_preview_meta(dc, brush, formats, tokens, &item.preview_meta, inner.left, inner.top + 174.0, inner.right, inner.bottom, alpha);
        }
        Some(InlineControl::Segmented {
            options,
            active_index,
        }) => {
            formats.draw_text(
                dc,
                brush,
                &formats.section,
                "QUICK SELECT",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top,
                    right: inner.right,
                    bottom: inner.top + 18.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.title,
                &item.title,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 24.0,
                    right: inner.right,
                    bottom: inner.top + 48.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );
            draw_segmented_group(
                dc,
                brush,
                formats,
                tokens,
                options,
                *active_index,
                None,
                None,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 62.0,
                    right: inner.right,
                    bottom: inner.top + 96.0,
                },
                &mut hit.option_pills,
            );
            formats.draw_text(
                dc,
                brush,
                &formats.subtitle,
                &item.subtitle,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 112.0,
                    right: inner.right,
                    bottom: inner.top + 134.0,
                },
                with_alpha(tokens.text_secondary, alpha),
            );
            draw_preview_meta(dc, brush, formats, tokens, &item.preview_meta, inner.left, inner.top + 150.0, inner.right, inner.bottom, alpha);
        }
        Some(InlineControl::ColorSwatch {
            rgba,
            hex,
            rgb,
            hsl,
            source,
        }) => {
            let swatch_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 4.0,
                right: inner.right,
                bottom: inner.top + 106.0,
            };
            let rt: &ID2D1RenderTarget = dc;
            let sw_rr = D2D1_ROUNDED_RECT {
                rect: swatch_rect,
                radiusX: 10.0,
                radiusY: 10.0,
            };
            let sw_c = to_d2d_color(Color::rgba(
                rgba[0],
                rgba[1],
                rgba[2],
                (rgba[3] as f32 / 255.0) * alpha,
            ));
            let bd_c = to_d2d_color(if tokens.is_dark {
                Color::rgba(255, 255, 255, 0.16)
            } else {
                Color::rgba(15, 23, 42, 0.14)
            });
            unsafe {
                brush.SetColor(&sw_c);
                rt.FillRoundedRectangle(&sw_rr, brush);
                brush.SetColor(&bd_c);
                rt.DrawRoundedRectangle(&sw_rr, brush, 1.0, None);
            }

            let mut ry = swatch_rect.bottom + 18.0;
            for (label, val) in [("HEX", hex.as_str()), ("RGB", rgb.as_str()), ("HSL", hsl.as_str())] {
                formats.draw_text(
                    dc,
                    brush,
                    &formats.section,
                    label,
                    D2D_RECT_F {
                        left: inner.left,
                        top: ry,
                        right: inner.left + 44.0,
                        bottom: ry + 24.0,
                    },
                    with_alpha(tokens.text_muted, alpha),
                );
                formats.draw_text_tabular(
                    dc,
                    brush,
                    &formats.mono_code,
                    val,
                    D2D_RECT_F {
                        left: inner.left + 48.0,
                        top: ry,
                        right: inner.right,
                        bottom: ry + 24.0,
                    },
                    with_alpha(tokens.text_primary, alpha),
                    DWRITE_TEXT_ALIGNMENT_TRAILING,
                );
                draw_divider(rt, brush, inner.left, inner.right, ry + 26.0, tokens.divider);
                ry += 30.0;
            }
            formats.draw_text(
                dc,
                brush,
                &formats.subtitle,
                source,
                D2D_RECT_F {
                    left: inner.left,
                    top: (inner.bottom - 20.0).max(ry + 4.0),
                    right: inner.right,
                    bottom: inner.bottom,
                },
                with_alpha(tokens.text_muted, alpha),
            );
        }
        Some(InlineControl::FilePreview {
            title,
            file_type,
            size_label,
            modified_label,
            snippet_lines,
        }) => {
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.title,
                title,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top,
                    right: inner.right,
                    bottom: inner.top + 24.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );
            let code_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 32.0,
                right: inner.right,
                bottom: (inner.bottom - 62.0).max(inner.top + 96.0),
            };
            let rt: &ID2D1RenderTarget = dc;
            let code_rr = D2D1_ROUNDED_RECT {
                rect: code_rect,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            let code_bg = to_d2d_color(if tokens.is_dark {
                Color::rgba(14, 17, 23, 0.72)
            } else {
                Color::rgba(241, 245, 249, 0.85)
            });
            let code_bd = to_d2d_color(tokens.divider);
            unsafe {
                brush.SetColor(&code_bg);
                rt.FillRoundedRectangle(&code_rr, brush);
                brush.SetColor(&code_bd);
                rt.DrawRoundedRectangle(&code_rr, brush, 0.75, None);
            }
            let mut ly = code_rect.top + 8.0;
            for line in snippet_lines {
                if ly + 16.0 > code_rect.bottom - 6.0 {
                    break;
                }
                formats.draw_text_ellipsis(
                    dc,
                    brush,
                    &formats.mono_code,
                    line,
                    D2D_RECT_F {
                        left: code_rect.left + 10.0,
                        top: ly,
                        right: code_rect.right - 10.0,
                        bottom: ly + 16.0,
                    },
                    with_alpha(tokens.text_secondary, alpha),
                );
                ly += 16.5;
            }

            // 3-column metadata grid.
            let meta_top = code_rect.bottom + 12.0;
            let col_w = (inner.right - inner.left) / 3.0;
            for (i, (k, v)) in [
                ("TYPE", file_type.as_str()),
                ("SIZE", size_label.as_str()),
                ("MODIFIED", modified_label.as_str()),
            ]
            .into_iter()
            .enumerate()
            {
                let cx = inner.left + (i as f32) * col_w;
                formats.draw_text(
                    dc,
                    brush,
                    &formats.section,
                    k,
                    D2D_RECT_F {
                        left: cx,
                        top: meta_top,
                        right: cx + col_w - 4.0,
                        bottom: meta_top + 16.0,
                    },
                    with_alpha(tokens.text_muted, alpha),
                );
                formats.draw_text_ellipsis(
                    dc,
                    brush,
                    &formats.subtitle,
                    v,
                    D2D_RECT_F {
                        left: cx,
                        top: meta_top + 16.0,
                        right: cx + col_w - 4.0,
                        bottom: meta_top + 36.0,
                    },
                    with_alpha(tokens.text_primary, alpha),
                );
            }
        }
        Some(InlineControl::LayoutGrid {
            layouts,
            active_index,
        }) => {
            formats.draw_text(
                dc,
                brush,
                &formats.section,
                "WINDOW SNAP PRESETS",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top,
                    right: inner.right,
                    bottom: inner.top + 18.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );
            let grid_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 28.0,
                right: inner.right,
                bottom: (inner.top + 198.0).min(inner.bottom - 12.0),
            };
            draw_layout_grid(
                dc,
                brush,
                formats,
                tokens,
                layouts,
                *active_index,
                grid_rect,
                None,
                &mut hit.option_pills,
            );
            draw_preview_meta(dc, brush, formats, tokens, &item.preview_meta, inner.left, grid_rect.bottom + 14.0, inner.right, inner.bottom, alpha);
        }
        Some(InlineControl::ShortcutHint {
            keys,
            alternate,
            description,
        }) => {
            let rt: &ID2D1RenderTarget = dc;
            let icon_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 12.0,
                right: inner.left + 32.0,
                bottom: inner.top + 44.0,
            };
            atlas.draw_icon(dc, brush, stroke, &item.icon, icon_rect, tokens);

            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.preview_title,
                &item.title,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 56.0,
                    right: inner.right,
                    bottom: inner.top + 84.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );

            // Render separated rounded keycaps (e.g. [Win] + [Space]).
            let mut kx = inner.left;
            let ky = inner.top + 102.0;
            let kh = 28.0;
            for (idx, part) in keys.split('+').map(str::trim).filter(|s| !s.is_empty()).enumerate() {
                if idx > 0 {
                    let plus_w = 18.0;
                    formats.draw_text_center(
                        dc,
                        brush,
                        &formats.subtitle,
                        "+",
                        D2D_RECT_F {
                            left: kx,
                            top: ky,
                            right: kx + plus_w,
                            bottom: ky + kh,
                        },
                        with_alpha(tokens.text_muted, alpha),
                    );
                    kx += plus_w;
                }
                let kw = (formats.measure_text_width(part, &formats.badge) + 20.0).max(34.0);
                if kx + kw > inner.right {
                    break;
                }
                draw_keycap(
                    dc,
                    brush,
                    formats,
                    D2D_RECT_F {
                        left: kx,
                        top: ky,
                        right: kx + kw,
                        bottom: ky + kh,
                    },
                    part,
                    tokens,
                );
                kx += kw;
            }

            if let Some(alt) = alternate.as_deref() {
                let mut abuf = StackBuf::<96>::new();
                let _ = write!(abuf, "Alternate: {alt}");
                formats.draw_text_ellipsis(
                    dc,
                    brush,
                    &formats.subtitle,
                    abuf.as_str(),
                    D2D_RECT_F {
                        left: inner.left,
                        top: ky + kh + 16.0,
                        right: inner.right,
                        bottom: ky + kh + 36.0,
                    },
                    with_alpha(tokens.text_secondary, alpha),
                );
            } else {
                formats.draw_text_ellipsis(
                    dc,
                    brush,
                    &formats.subtitle,
                    description,
                    D2D_RECT_F {
                        left: inner.left,
                        top: ky + kh + 16.0,
                        right: inner.right,
                        bottom: ky + kh + 36.0,
                    },
                    with_alpha(tokens.text_secondary, alpha),
                );
            }

            // Signature subtle accent bar at bottom of the shortcut card (matching guz-hero.png).
            let bar_y = (inner.bottom - 14.0).max(ky + kh + 48.0);
            let bar_h = 5.0;
            let track_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: inner.left,
                    top: bar_y,
                    right: inner.right,
                    bottom: bar_y + bar_h,
                },
                radiusX: 2.5,
                radiusY: 2.5,
            };
            let fill_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: inner.left,
                    top: bar_y,
                    right: inner.left + (inner.right - inner.left) * 0.52,
                    bottom: bar_y + bar_h,
                },
                radiusX: 2.5,
                radiusY: 2.5,
            };
            let track_c = to_d2d_color(if tokens.is_dark {
                Color::rgba(255, 255, 255, 0.12)
            } else {
                Color::rgba(15, 23, 42, 0.10)
            });
            let fill_c = to_d2d_color(with_alpha(tokens.accent, alpha));
            unsafe {
                brush.SetColor(&track_c);
                rt.FillRoundedRectangle(&track_rr, brush);
                brush.SetColor(&fill_c);
                rt.FillRoundedRectangle(&fill_rr, brush);
            }
        }
        Some(InlineControl::ClipboardPreview {
            kind_label,
            captured_label,
            snippet_lines,
        }) => {
            let rt: &ID2D1RenderTarget = dc;
            formats.draw_text(
                dc,
                brush,
                &formats.section,
                "CLIPBOARD PREVIEW",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top,
                    right: inner.right,
                    bottom: inner.top + 18.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );

            let code_rect = D2D_RECT_F {
                left: inner.left,
                top: inner.top + 26.0,
                right: inner.right,
                bottom: (inner.bottom - 86.0).max(inner.top + 104.0),
            };
            let code_rr = D2D1_ROUNDED_RECT {
                rect: code_rect,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            let code_bg = to_d2d_color(if tokens.is_dark {
                Color::rgba(12, 16, 23, 0.78)
            } else {
                Color::rgba(241, 245, 249, 0.90)
            });
            let code_bd = to_d2d_color(tokens.divider);
            unsafe {
                brush.SetColor(&code_bg);
                rt.FillRoundedRectangle(&code_rr, brush);
                brush.SetColor(&code_bd);
                rt.DrawRoundedRectangle(&code_rr, brush, 0.8, None);
            }

            let mut ly = code_rect.top + 10.0;
            for line in snippet_lines {
                if ly + 17.0 > code_rect.bottom - 6.0 {
                    break;
                }
                formats.draw_text_ellipsis(
                    dc,
                    brush,
                    &formats.mono_code,
                    line,
                    D2D_RECT_F {
                        left: code_rect.left + 12.0,
                        top: ly,
                        right: code_rect.right - 12.0,
                        bottom: ly + 17.0,
                    },
                    with_alpha(tokens.text_primary, alpha),
                );
                ly += 17.5;
            }

            let mut my = code_rect.bottom + 14.0;
            for (k, v) in [("Kind", kind_label.as_str()), ("Captured", captured_label.as_str())] {
                formats.draw_text(
                    dc,
                    brush,
                    &formats.subtitle,
                    k,
                    D2D_RECT_F {
                        left: inner.left,
                        top: my,
                        right: inner.left + 76.0,
                        bottom: my + 20.0,
                    },
                    with_alpha(tokens.text_muted, alpha),
                );
                formats.draw_text_right(
                    dc,
                    brush,
                    &formats.subtitle,
                    v,
                    D2D_RECT_F {
                        left: inner.left + 78.0,
                        top: my,
                        right: inner.right,
                        bottom: my + 20.0,
                    },
                    with_alpha(tokens.text_primary, alpha),
                );
                my += 22.0;
            }

            // Privacy row with green shield icon matching guz_clipboard_showcase.
            formats.draw_text(
                dc,
                brush,
                &formats.subtitle,
                "Privacy",
                D2D_RECT_F {
                    left: inner.left,
                    top: my,
                    right: inner.left + 58.0,
                    bottom: my + 20.0,
                },
                with_alpha(tokens.text_muted, alpha),
            );
            let priv_text = "Password managers skipped";
            let priv_w = formats.measure_text_width(priv_text, &formats.subtitle);
            let shield_r = D2D_RECT_F {
                left: (inner.right - priv_w - 20.0).max(inner.left + 60.0),
                top: my + 2.0,
                right: (inner.right - priv_w - 4.0).max(inner.left + 76.0),
                bottom: my + 18.0,
            };
            draw_builtin_icon_styled(
                dc,
                brush,
                stroke,
                crate::core::BuiltinIcon::Shield,
                shield_r,
                tokens,
                false,
                Some(with_alpha(tokens.success, alpha)),
            );
            formats.draw_text_right(
                dc,
                brush,
                &formats.subtitle,
                priv_text,
                D2D_RECT_F {
                    left: shield_r.right + 2.0,
                    top: my,
                    right: inner.right,
                    bottom: my + 20.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );
        }
        None => {
            // Default App / Item preview card.
            let icon_size = 52.0;
            let cx = (inner.left + inner.right) * 0.5;
            let icon_rect = D2D_RECT_F {
                left: cx - icon_size * 0.5,
                top: inner.top + 12.0,
                right: cx + icon_size * 0.5,
                bottom: inner.top + 12.0 + icon_size,
            };
            atlas.draw_icon(dc, brush, stroke, &item.icon, icon_rect, tokens);

            formats.draw_text_center(
                dc,
                brush,
                &formats.title,
                &item.title,
                D2D_RECT_F {
                    left: inner.left,
                    top: icon_rect.bottom + 12.0,
                    right: inner.right,
                    bottom: icon_rect.bottom + 34.0,
                },
                with_alpha(tokens.text_primary, alpha),
            );
            formats.draw_text_center(
                dc,
                brush,
                &formats.subtitle,
                &item.subtitle,
                D2D_RECT_F {
                    left: inner.left,
                    top: icon_rect.bottom + 34.0,
                    right: inner.right,
                    bottom: icon_rect.bottom + 54.0,
                },
                with_alpha(tokens.text_secondary, alpha),
            );

            let rt: &ID2D1RenderTarget = dc;
            let div_y = icon_rect.bottom + 66.0;
            draw_divider(rt, brush, inner.left, inner.right, div_y, tokens.divider);

            draw_preview_meta(
                dc,
                brush,
                formats,
                tokens,
                &item.preview_meta,
                inner.left,
                div_y + 12.0,
                inner.right,
                inner.bottom - 34.0,
                alpha,
            );

            // Top action chips summary at bottom.
            if !item.actions.is_empty() {
                let mut ax = inner.left;
                let ay = inner.bottom - 22.0;
                for act in item.actions.iter().take(2) {
                    let aw = (formats.measure_text_width(act.label, &formats.keycap) + 18.0).min(120.0);
                    if ax + aw > inner.right {
                        break;
                    }
                    draw_pill(
                        dc,
                        brush,
                        formats,
                        D2D_RECT_F {
                            left: ax,
                            top: ay,
                            right: ax + aw,
                            bottom: ay + 22.0,
                        },
                        act.label,
                        tokens.keycap_fill,
                        tokens.keycap_border,
                        tokens.text_secondary,
                        6.0,
                    );
                    ax += aw + 6.0;
                }
            }
        }
    }
}

fn draw_empty_preview(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    rect: D2D_RECT_F,
) {
    draw_elevated_card(dc, brush, rect, 12.0, tokens);
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5 - 12.0;
    draw_builtin_icon(
        dc,
        brush,
        stroke,
        crate::core::BuiltinIcon::App,
        D2D_RECT_F {
            left: cx - 22.0,
            top: cy - 22.0,
            right: cx + 22.0,
            bottom: cy + 22.0,
        },
        tokens,
    );
    formats.draw_text_center(
        dc,
        brush,
        &formats.subtitle,
        "Type to search Guz",
        D2D_RECT_F {
            left: rect.left + 12.0,
            top: cy + 32.0,
            right: rect.right - 12.0,
            bottom: cy + 54.0,
        },
        tokens.text_muted,
    );
}

/// Renders the `Tab` Action Drawer inside the right-hand elevated card (matching guz-light-actions.png).
#[allow(clippy::too_many_arguments)]
fn draw_action_drawer(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    item: &ResultItem,
    selected_action: usize,
    hold_progress: Option<(usize, f32)>,
    rect: D2D_RECT_F,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    draw_elevated_card(dc, brush, rect, 12.0, tokens);
    let inner = inset_rect(rect, 14.0, 14.0);

    formats.draw_text(
        dc,
        brush,
        &formats.section,
        "ACTIONS",
        D2D_RECT_F {
            left: inner.left + 2.0,
            top: inner.top,
            right: inner.right - 2.0,
            bottom: inner.top + 18.0,
        },
        tokens.text_muted,
    );

    let row_h = 40.0;
    let row_gap = 8.0;
    let mut y = inner.top + 28.0;
    for (idx, act) in item.actions.iter().enumerate() {
        if y + row_h > inner.bottom {
            break;
        }
        let r = D2D_RECT_F {
            left: inner.left,
            top: y,
            right: inner.right,
            bottom: y + row_h,
        };
        hit.action_rows.push((idx, r));

        let is_sel = idx == selected_action;
        let is_danger = act.kind == ActionKind::Remove;
        let is_warn = matches!(act.kind, ActionKind::KillProcess | ActionKind::RestartProcess);
        let active_hold = hold_progress.and_then(|(hi, p)| {
            if hi == idx {
                Some(p.clamp(0.0, 1.0))
            } else {
                None
            }
        });

        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: 8.5,
            radiusY: 8.5,
        };
        let card_bg = if is_danger {
            with_alpha(tokens.danger, if is_sel { 0.11 } else { 0.06 })
        } else if is_sel {
            tokens.selection_fill
        } else if tokens.is_dark {
            Color::rgba(255, 255, 255, 0.04)
        } else {
            Color::rgba(255, 255, 255, 0.72)
        };
        let card_bd = if is_danger {
            with_alpha(
                tokens.danger,
                if active_hold.is_some() {
                    0.82
                } else if is_sel {
                    0.64
                } else {
                    0.34
                },
            )
        } else if is_sel {
            with_alpha(tokens.accent, 0.55)
        } else {
            tokens.keycap_border
        };

        let bg_d2d = to_d2d_color(card_bg);
        let bd_d2d = to_d2d_color(card_bd);
        unsafe {
            brush.SetColor(&bg_d2d);
            rt.FillRoundedRectangle(&rr, brush);
            if let Some(prog) = active_hold {
                let fill_w = ((r.right - r.left) * prog).max(8.0);
                let prog_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: r.left,
                        top: r.top,
                        right: (r.left + fill_w).min(r.right),
                        bottom: r.bottom,
                    },
                    radiusX: 8.5,
                    radiusY: 8.5,
                };
                let fill_c = to_d2d_color(with_alpha(tokens.danger, 0.24));
                brush.SetColor(&fill_c);
                rt.FillRoundedRectangle(&prog_rr, brush);
            }
            brush.SetColor(&bd_d2d);
            rt.DrawRoundedRectangle(
                &rr,
                brush,
                if is_sel || active_hold.is_some() { 1.15 } else { 0.85 },
                None,
            );
        }

        let icon_r = D2D_RECT_F {
            left: r.left + 10.0,
            top: y + 10.0,
            right: r.left + 30.0,
            bottom: y + 30.0,
        };
        draw_builtin_icon_styled(
            dc,
            brush,
            stroke,
            act.icon,
            icon_r,
            tokens,
            false,
            if is_danger {
                Some(tokens.danger)
            } else if is_warn {
                Some(tokens.warning)
            } else {
                None
            },
        );

        let mut right = r.right - 10.0;
        if !act.shortcut.is_empty() {
            let kw = (formats.measure_text_width(act.shortcut, &formats.keycap) + 14.0).max(24.0);
            let k_rect = D2D_RECT_F {
                left: right - kw,
                top: y + 9.5,
                right: right,
                bottom: y + 30.5,
            };
            draw_keycap(dc, brush, formats, k_rect, act.shortcut, tokens);
            right = k_rect.left - 8.0;
        }

        let mut hold_badge_buf = StackBuf::<16>::new();
        let display_badge = if let Some((_, p)) = hold_progress.filter(|(hi, _)| *hi == idx) {
            let _ = write!(hold_badge_buf, "{}%", (p.clamp(0.0, 1.0) * 100.0).round() as u32);
            Some(hold_badge_buf.as_str())
        } else {
            act.badge.as_deref()
        };

        if let Some(badge) = display_badge {
            let bw = (formats.measure_text_width(badge, &formats.badge) + 14.0).clamp(38.0, 96.0);
            let b_rect = D2D_RECT_F {
                left: right - bw,
                top: y + 9.5,
                right: right,
                bottom: y + 30.5,
            };
            draw_pill(
                dc,
                brush,
                formats,
                b_rect,
                badge,
                if is_danger {
                    with_alpha(tokens.danger, 0.16)
                } else if is_warn {
                    with_alpha(tokens.warning, 0.18)
                } else {
                    tokens.keycap_fill
                },
                if is_danger {
                    with_alpha(tokens.danger, 0.42)
                } else if is_warn {
                    with_alpha(tokens.warning, 0.40)
                } else {
                    tokens.keycap_border
                },
                if is_danger {
                    tokens.danger
                } else if is_warn {
                    tokens.warning
                } else {
                    tokens.text_secondary
                },
                6.0,
            );
            right = b_rect.left - 8.0;
        }

        formats.draw_text_ellipsis(
            dc,
            brush,
            &formats.title,
            act.label,
            D2D_RECT_F {
                left: icon_r.right + 10.0,
                top: y,
                right: right.max(icon_r.right + 24.0),
                bottom: y + row_h,
            },
            if is_danger {
                tokens.danger
            } else if is_warn {
                tokens.warning
            } else {
                tokens.text_primary
            },
        );

        y += row_h + row_gap;
    }
}

/// Renders the full-width Monitor & Display Control dashboard (`UiMode::MonitorControl`),
/// matching `docs/assets/guz-monitor.png` 1:1.
#[allow(clippy::too_many_arguments)]
pub fn draw_monitor_control(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    _stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    width_dp: f32,
    card_h_dp: f32,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let mon = &state.monitor_status;
    let left = OUTER_PAD + 4.0;
    let right = width_dp - OUTER_PAD - 4.0;
    let top = SEARCH_BAR_H + PILL_STRIP_H + 10.0;
    let bottom = (card_h_dp - FOOTER_H - 12.0).max(top + 260.0);

    // Header row: `▸ DISPLAY` + monitor model on left; compact KVM Host pills + DDC/CI badge on right.
    let f_kvm = state.monitor_focus == Some(5);
    let mut hdr_buf = StackBuf::<96>::new();
    let _ = write!(hdr_buf, "▸ DISPLAY · {}", mon.model_name);
    formats.draw_text_ellipsis(
        dc,
        brush,
        &formats.section,
        hdr_buf.as_str(),
        D2D_RECT_F {
            left,
            top,
            right: right - 230.0,
            bottom: top + 20.0,
        },
        tokens.text_muted,
    );

    let status_lbl = if mon.connected {
        "DDC/CI Live"
    } else {
        "Simulated"
    };
    let status_c = if mon.connected {
        tokens.success
    } else {
        tokens.warning
    };
    let st_w = (formats.measure_text_width(status_lbl, &formats.badge) + 16.0).max(74.0);
    let st_rect = D2D_RECT_F {
        left: right - st_w,
        top: top - 1.0,
        right,
        bottom: top + 21.0,
    };
    draw_pill(
        dc,
        brush,
        formats,
        st_rect,
        status_lbl,
        with_alpha(status_c, 0.16),
        with_alpha(status_c, 0.36),
        status_c,
        10.0,
    );

    // Compact KVM Host 1 / Host 2 switcher tucked beside status pill.
    let kvm_w = 54.0;
    let mut kvm_r = st_rect.left - 8.0;
    for (idx, lbl) in [(1usize, "KVM 2"), (0usize, "KVM 1")] {
        let kr = D2D_RECT_F {
            left: kvm_r - kvm_w,
            top: top - 1.0,
            right: kvm_r,
            bottom: top + 21.0,
        };
        hit.monitor_kvm[idx] = kr;
        let active = mon.active_kvm == idx;
        let focused = f_kvm && state.monitor_cursor_kvm == idx;
        draw_pill(
            dc,
            brush,
            formats,
            kr,
            lbl,
            if active {
                tokens.accent
            } else {
                tokens.keycap_fill
            },
            if focused {
                tokens.accent
            } else if active {
                with_alpha(tokens.on_accent(), 0.25)
            } else {
                tokens.keycap_border
            },
            if active {
                tokens.on_accent()
            } else if focused {
                tokens.accent
            } else {
                tokens.text_secondary
            },
            10.0,
        );
        kvm_r = kr.left - 5.0;
    }

    // 3 full-width horizontal slider rows (Brightness, Contrast, Volume).
    let sliders = [
        ("Brightness", mon.brightness, 0, 100),
        ("Contrast", mon.contrast, 0, 100),
        ("Volume", mon.volume, 0, 100),
    ];
    let row_h = 38.0;
    let row_gap = 6.0;
    let mut sy = top + 28.0;
    for (i, (label, val, min, max)) in sliders.into_iter().enumerate() {
        let is_focused = state.monitor_focus == Some(i);
        let row_rect = D2D_RECT_F {
            left,
            top: sy,
            right,
            bottom: sy + row_h,
        };
        if is_focused {
            let frr = D2D1_ROUNDED_RECT {
                rect: row_rect,
                radiusX: 9.0,
                radiusY: 9.0,
            };
            let bg = to_d2d_color(tokens.selection_fill);
            let bd = to_d2d_color(tokens.accent);
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&frr, brush);
                brush.SetColor(&bd);
                rt.DrawRoundedRectangle(&frr, brush, 1.5, None);
            }
        } else {
            draw_divider(
                rt,
                brush,
                left + 4.0,
                right - 4.0,
                sy + row_h + row_gap * 0.5,
                with_alpha(tokens.divider, 0.55),
            );
        }

        formats.draw_text(
            dc,
            brush,
            &formats.title,
            label,
            D2D_RECT_F {
                left: left + 12.0,
                top: sy,
                right: left + 114.0,
                bottom: sy + row_h,
            },
            tokens.text_primary,
        );

        let tr = D2D_RECT_F {
            left: left + 122.0,
            top: sy + 6.0,
            right: right - 64.0,
            bottom: sy + row_h - 6.0,
        };
        let norm = (val - min) as f32 / (max - min).max(1) as f32;
        draw_slider_track(dc, brush, tr, norm, tokens);
        hit.monitor_sliders[i] = (tr, min, max);

        let mut vb = StackBuf::<16>::new();
        let _ = write!(vb, "{val}%");
        formats.draw_text_tabular(
            dc,
            brush,
            &formats.title,
            vb.as_str(),
            D2D_RECT_F {
                left: right - 58.0,
                top: sy,
                right: right - 12.0,
                bottom: sy + row_h,
            },
            tokens.text_primary,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        );

        sy += row_h + row_gap;
    }

    // 2-column segmented controls row: INPUT (left) and COLOR PRESET (right).
    let seg_label_y = sy + 8.0;
    let col_gap = 18.0;
    let half_w = ((right - left) - col_gap) * 0.5;
    let f_input = state.monitor_focus == Some(3);
    let f_preset = state.monitor_focus == Some(4);
    let f_layout = state.monitor_focus == Some(6);

    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_input { "▸ INPUT" } else { "INPUT" },
        D2D_RECT_F {
            left,
            top: seg_label_y,
            right: left + half_w,
            bottom: seg_label_y + 16.0,
        },
        if f_input { tokens.accent } else { tokens.text_muted },
    );
    draw_segmented_group(
        dc,
        brush,
        formats,
        tokens,
        &mon.inputs,
        mon.active_input,
        mon.pending_input,
        f_input.then_some(state.monitor_cursor_input),
        D2D_RECT_F {
            left,
            top: seg_label_y + 20.0,
            right: left + half_w,
            bottom: seg_label_y + 52.0,
        },
        &mut hit.monitor_inputs,
    );

    let preset_l = left + half_w + col_gap;
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_preset { "▸ COLOR PRESET" } else { "COLOR PRESET" },
        D2D_RECT_F {
            left: preset_l,
            top: seg_label_y,
            right,
            bottom: seg_label_y + 16.0,
        },
        if f_preset { tokens.accent } else { tokens.text_muted },
    );
    draw_segmented_group(
        dc,
        brush,
        formats,
        tokens,
        &mon.presets,
        mon.active_preset,
        mon.pending_preset,
        f_preset.then_some(state.monitor_cursor_preset),
        D2D_RECT_F {
            left: preset_l,
            top: seg_label_y + 20.0,
            right,
            bottom: seg_label_y + 52.0,
        },
        &mut hit.monitor_presets,
    );

    // Full-width 1x4 EASY ARRANGE wireframe card row.
    let arrange_label_y = seg_label_y + 66.0;
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_layout { "▸ EASY ARRANGE" } else { "EASY ARRANGE" },
        D2D_RECT_F {
            left,
            top: arrange_label_y,
            right,
            bottom: arrange_label_y + 16.0,
        },
        if f_layout { tokens.accent } else { tokens.text_muted },
    );
    let snap_rect = D2D_RECT_F {
        left,
        top: arrange_label_y + 20.0,
        right,
        bottom: (bottom - 2.0).max(arrange_label_y + 92.0),
    };
    draw_layout_grid(
        dc,
        brush,
        formats,
        tokens,
        &DEFAULT_SNAP_LAYOUTS,
        mon.active_layout,
        snap_rect,
        f_layout.then_some(state.monitor_cursor_layout),
        &mut hit.monitor_layouts,
    );
}

/// Renders the clean Settings & Hotkey Guard view (`UiMode::Settings`).
#[allow(clippy::too_many_arguments)]
pub fn draw_settings(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    width_dp: f32,
    card_h_dp: f32,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let list_rect = D2D_RECT_F {
        left: OUTER_PAD + 2.0,
        top: SEARCH_BAR_H + 14.0,
        right: width_dp - OUTER_PAD - 2.0,
        bottom: (card_h_dp - FOOTER_H - 14.0).max(SEARCH_BAR_H + 120.0),
    };
    draw_elevated_card(dc, brush, list_rect, 12.0, tokens);

    // Card header: uppercase title on left; compact metadata subtitle underneath.
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        "PLUGINS & HOTKEY GUARD",
        D2D_RECT_F {
            left: list_rect.left + 18.0,
            top: list_rect.top + 16.0,
            right: list_rect.right - 220.0,
            bottom: list_rect.top + 34.0,
        },
        tokens.text_muted,
    );

    let mut meta_buf = StackBuf::<64>::new();
    let backdrop = if state.use_acrylic { "Acrylic" } else { "Mica" };
    let theme = if state.is_dark { "Dark" } else { "Light" };
    let _ = write!(meta_buf, "{} · {} · {}", state.hotkey_label, backdrop, theme);
    formats.draw_text(
        dc,
        brush,
        &formats.subtitle,
        meta_buf.as_str(),
        D2D_RECT_F {
            left: list_rect.left + 18.0,
            top: list_rect.top + 36.0,
            right: list_rect.right - 220.0,
            bottom: list_rect.top + 54.0,
        },
        tokens.text_muted,
    );

    if state.plugin_toggles.is_empty() {
        formats.draw_text_center(
            dc,
            brush,
            &formats.subtitle,
            "All compiled plugins active",
            list_rect,
            tokens.text_muted,
        );
        return;
    }

    let rows_top = list_rect.top + 62.0;
    let avail_h = (list_rect.bottom - rows_top - 6.0).max(40.0);
    let count = state.plugin_toggles.len();
    let row_h = (avail_h / (count as f32)).clamp(38.0, 56.0);
    let show_sub = row_h >= 42.0;

    let mut y = rows_top;
    for (idx, plugin) in state.plugin_toggles.iter().enumerate() {
        if y + row_h > list_rect.bottom {
            break;
        }
        let r = D2D_RECT_F {
            left: list_rect.left + 18.0,
            top: y,
            right: list_rect.right - 18.0,
            bottom: y + row_h,
        };
        let is_sel = idx == state.selected_index;
        if is_sel {
            let hi_rect = D2D_RECT_F {
                left: list_rect.left + 2.0,
                top: y + 1.0,
                right: list_rect.right - 2.0,
                bottom: y + row_h - 1.0,
            };
            let hi = D2D1_ROUNDED_RECT {
                rect: hi_rect,
                radiusX: 6.0,
                radiusY: 6.0,
            };
            let bg = to_d2d_color(tokens.selection_fill);
            let bar = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: list_rect.left + 2.0,
                    top: y + 4.0,
                    right: list_rect.left + 5.0,
                    bottom: y + row_h - 4.0,
                },
                radiusX: 1.5,
                radiusY: 1.5,
            };
            let acc_c = to_d2d_color(tokens.accent);
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&hi, brush);
                brush.SetColor(&acc_c);
                rt.FillRoundedRectangle(&bar, brush);
            }
        }

        if show_sub {
            let title_y = y + (row_h - 34.0) * 0.5;
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.title,
                plugin.name,
                D2D_RECT_F {
                    left: r.left,
                    top: title_y,
                    right: r.right - 64.0,
                    bottom: title_y + 18.0,
                },
                tokens.text_primary,
            );
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.subtitle,
                plugin.description,
                D2D_RECT_F {
                    left: r.left,
                    top: title_y + 18.0,
                    right: r.right - 64.0,
                    bottom: title_y + 34.0,
                },
                tokens.text_secondary,
            );
        } else {
            formats.draw_text_ellipsis(
                dc,
                brush,
                &formats.title,
                plugin.name,
                D2D_RECT_F {
                    left: r.left,
                    top: y,
                    right: r.right - 64.0,
                    bottom: y + row_h,
                },
                tokens.text_primary,
            );
        }

        // Sleek Windows 11 pill toggle switch (no redundant ON/OFF text).
        let sw_rect = D2D_RECT_F {
            left: r.right - 42.0,
            top: y + (row_h - 22.0) * 0.5,
            right: r.right,
            bottom: y + (row_h + 22.0) * 0.5,
        };
        let row_hit = D2D_RECT_F {
            left: list_rect.left + 4.0,
            top: y + 1.0,
            right: list_rect.right - 4.0,
            bottom: y + row_h - 1.0,
        };
        hit.plugin_toggles.push((idx, row_hit));
        draw_toggle_switch(rt, brush, sw_rect, plugin.enabled, tokens);

        if idx + 1 < count && y + row_h + 2.0 < list_rect.bottom {
            draw_divider(
                rt,
                brush,
                r.left,
                r.right,
                y + row_h,
                with_alpha(tokens.divider, 0.7),
            );
        }
        y += row_h;
    }
}

/// Renders the compact bottom footer bar with crisp keycap hints and optional toast pill.
pub fn draw_footer(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    width_dp: f32,
    card_h_dp: f32,
) {
    let rt: &ID2D1RenderTarget = dc;
    let fy = card_h_dp - FOOTER_H;
    draw_divider(rt, brush, 0.0, width_dp, fy, tokens.divider);

    let is_calc_selected = state
        .results
        .get(state.selected_index)
        .map(|r| matches!(r.inline_control, Some(InlineControl::CalcHero { .. })))
        .unwrap_or(false);

    let items: &[(&str, &str)] = match state.mode {
        UiMode::ActionDrawer => &[
            ("↑↓", "Navigate"),
            ("Hold ↵", "Delete"),
            ("Tab", "Close"),
            ("Esc", "Clear"),
        ],
        UiMode::MonitorControl => &[
            ("Tab", "Focus"),
            ("←/→", "Adjust"),
            ("↵", "Apply"),
            ("Esc", "Clear"),
        ],
        UiMode::Settings => &[
            ("↑↓", "Navigate"),
            ("Space", "Toggle"),
            ("Esc", "Close"),
        ],
        UiMode::Clipboard => &[
            ("↑↓", "Navigate"),
            ("Tab", "Actions"),
            ("↵", "Paste"),
            ("Esc", "Clear"),
        ],
        _ if is_calc_selected => &[
            ("↑↓", "Navigate"),
            ("↵", "Copy"),
            ("Shift+↵", "Copy Expr"),
            ("Esc", "Clear"),
        ],
        _ => &[
            ("↑↓", "Navigate"),
            ("Tab", "Actions"),
            ("↵", "Run"),
            ("Esc", "Clear"),
        ],
    };

    let mut x = 16.0;
    let cy = fy + FOOTER_H * 0.5;
    for &(key, label) in items {
        let kw = (formats.measure_text_width(key, &formats.keycap) + 12.0).max(22.0);
        let k_rect = D2D_RECT_F {
            left: x,
            top: cy - 10.0,
            right: x + kw,
            bottom: cy + 10.0,
        };
        draw_keycap(dc, brush, formats, k_rect, key, tokens);
        x = k_rect.right + 6.0;

        let lw = formats.measure_text_width(label, &formats.subtitle) + 4.0;
        formats.draw_text(
            dc,
            brush,
            &formats.subtitle,
            label,
            D2D_RECT_F {
                left: x,
                top: fy,
                right: x + lw,
                bottom: card_h_dp,
            },
            tokens.text_muted,
        );
        x += lw + 14.0;
    }

    // Right side: transient toast pill when active.
    let right_end = width_dp - 16.0;
    if let Some(toast) = state.toast.as_deref() {
        let tw = (formats.measure_text_width(toast, &formats.badge) + 18.0).clamp(64.0, 240.0);
        draw_pill(
            dc,
            brush,
            formats,
            D2D_RECT_F {
                left: right_end - tw,
                top: cy - 10.5,
                right: right_end,
                bottom: cy + 10.5,
            },
            toast,
            with_alpha(tokens.success, 0.16),
            with_alpha(tokens.success, 0.36),
            tokens.success,
            10.0,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_preview_meta(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    meta: &[(&'static str, String)],
    left: f32,
    mut y: f32,
    right: f32,
    bottom: f32,
    alpha: f32,
) {
    for (k, v) in meta {
        if y + 20.0 > bottom {
            break;
        }
        formats.draw_text(
            dc,
            brush,
            &formats.section,
            k,
            D2D_RECT_F {
                left,
                top: y,
                right: left + 86.0,
                bottom: y + 20.0,
            },
            with_alpha(tokens.text_muted, alpha),
        );
        formats.draw_text_ellipsis(
            dc,
            brush,
            &formats.subtitle,
            v,
            D2D_RECT_F {
                left: left + 88.0,
                top: y,
                right,
                bottom: y + 20.0,
            },
            with_alpha(tokens.text_primary, alpha),
        );
        y += 22.0;
    }
}

fn draw_elevated_card(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    rect: D2D_RECT_F,
    radius: f32,
    tokens: &ThemeTokens,
) {
    let rt: &ID2D1RenderTarget = dc;
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    };
    let bg = to_d2d_color(tokens.elevated_card);
    let border = to_d2d_color(tokens.divider);
    unsafe {
        brush.SetColor(&bg);
        rt.FillRoundedRectangle(&rr, brush);
        brush.SetColor(&border);
        rt.DrawRoundedRectangle(&rr, brush, 1.0, None);
    }
}

fn draw_slider_track(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    rect: D2D_RECT_F,
    norm_value: f32,
    tokens: &ThemeTokens,
) {
    let rt: &ID2D1RenderTarget = dc;
    let t = norm_value.clamp(0.0, 1.0);
    let cy = (rect.top + rect.bottom) * 0.5;
    let track_h = 4.5;
    let track_l = rect.left + 8.0;
    let track_r = (rect.right - 8.0).max(track_l + 8.0);
    let fill_x = track_l + (track_r - track_l) * t;

    let bg_rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: track_l,
            top: cy - track_h * 0.5,
            right: track_r,
            bottom: cy + track_h * 0.5,
        },
        radiusX: track_h * 0.5,
        radiusY: track_h * 0.5,
    };
    let fg_rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: track_l,
            top: cy - track_h * 0.5,
            right: fill_x.max(track_l + track_h),
            bottom: cy + track_h * 0.5,
        },
        radiusX: track_h * 0.5,
        radiusY: track_h * 0.5,
    };

    let bg_c = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.16)
    } else {
        Color::rgba(15, 23, 42, 0.14)
    });
    let acc_c = to_d2d_color(tokens.accent);
    let thumb_center = to_d2d_color(if tokens.is_dark {
        Color::rgba(36, 44, 58, 1.0)
    } else {
        Color::rgba(255, 255, 255, 1.0)
    });
    let thumb_ring = to_d2d_color(if tokens.is_dark {
        Color::rgba(216, 228, 245, 0.92)
    } else {
        tokens.accent
    });
    let thumb = D2D1_ELLIPSE {
        point: Vector2 { x: fill_x, y: cy },
        radiusX: 7.2,
        radiusY: 7.2,
    };

    unsafe {
        brush.SetColor(&bg_c);
        rt.FillRoundedRectangle(&bg_rr, brush);
        brush.SetColor(&acc_c);
        rt.FillRoundedRectangle(&fg_rr, brush);
        brush.SetColor(&thumb_center);
        rt.FillEllipse(&thumb, brush);
        brush.SetColor(&thumb_ring);
        rt.DrawEllipse(&thumb, brush, 1.6, None);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_group(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    options: &[String],
    active_index: usize,
    pending_index: Option<usize>,
    focused_index: Option<usize>,
    rect: D2D_RECT_F,
    out_rects: &mut Vec<(usize, D2D_RECT_F)>,
) {
    if options.is_empty() {
        return;
    }
    let rt: &ID2D1RenderTarget = dc;
    let outer_rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: 9.0,
        radiusY: 9.0,
    };
    let outer_bg = to_d2d_color(if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.06)
    } else {
        Color::rgba(15, 23, 42, 0.05)
    });
    let outer_bd = to_d2d_color(if focused_index.is_some() {
        with_alpha(tokens.accent, 0.62)
    } else {
        tokens.keycap_border
    });
    unsafe {
        brush.SetColor(&outer_bg);
        rt.FillRoundedRectangle(&outer_rr, brush);
        brush.SetColor(&outer_bd);
        rt.DrawRoundedRectangle(&outer_rr, brush, if focused_index.is_some() { 1.15 } else { 0.8 }, None);
    }

    let pad = 3.0;
    let cell_w = ((rect.right - rect.left) - pad * 2.0) / (options.len() as f32);
    let on_acc = tokens.on_accent();
    for (idx, opt) in options.iter().enumerate() {
        let cr = D2D_RECT_F {
            left: rect.left + pad + (idx as f32) * cell_w,
            top: rect.top + pad,
            right: rect.left + pad + ((idx + 1) as f32) * cell_w,
            bottom: rect.bottom - pad,
        };
        out_rects.push((idx, cr));
        let is_active = idx == active_index;
        let is_pending = pending_index == Some(idx) && !is_active;
        let is_focused = focused_index == Some(idx);
        if is_active || is_pending || is_focused {
            let rr = D2D1_ROUNDED_RECT {
                rect: cr,
                radiusX: 6.5,
                radiusY: 6.5,
            };
            let bg = to_d2d_color(if is_pending {
                with_alpha(tokens.warning, 0.22)
            } else if is_active {
                tokens.accent
            } else {
                Color::rgba(255, 255, 255, if tokens.is_dark { 0.08 } else { 0.65 })
            });
            let bd = to_d2d_color(if is_focused {
                if is_active { on_acc } else { tokens.accent }
            } else if is_pending {
                with_alpha(tokens.warning, 0.65)
            } else {
                with_alpha(on_acc, 0.20)
            });
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&rr, brush);
                brush.SetColor(&bd);
                rt.DrawRoundedRectangle(&rr, brush, if is_focused { 1.35 } else { 0.75 }, None);
            }
        }
        formats.draw_text_center(
            dc,
            brush,
            &formats.badge,
            opt,
            cr,
            if is_pending {
                tokens.warning
            } else if is_active {
                on_acc
            } else if is_focused {
                tokens.text_primary
            } else {
                tokens.text_secondary
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_layout_grid(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    layouts: &[LayoutOption],
    active_index: usize,
    rect: D2D_RECT_F,
    focused_index: Option<usize>,
    out_rects: &mut Vec<(usize, D2D_RECT_F)>,
) {
    let rt: &ID2D1RenderTarget = dc;
    let gap = 10.0;
    let single_row = (rect.right - rect.left) >= 420.0;
    let (cols, rows) = if single_row { (4usize, 1usize) } else { (2usize, 2usize) };
    let cw = ((rect.right - rect.left) - gap * (cols as f32 - 1.0)).max(24.0) / cols as f32;
    let ch = ((rect.bottom - rect.top) - gap * (rows as f32 - 1.0)).max(24.0) / rows as f32;

    for (idx, layout) in layouts.iter().take(4).enumerate() {
        let c = idx % cols;
        let r = idx / cols;
        let card = D2D_RECT_F {
            left: rect.left + (c as f32) * (cw + gap),
            top: rect.top + (r as f32) * (ch + gap),
            right: rect.left + (c as f32) * (cw + gap) + cw,
            bottom: rect.top + (r as f32) * (ch + gap) + ch,
        };
        out_rects.push((idx, card));

        let active = idx == active_index;
        let focused = focused_index == Some(idx);
        let rr = D2D1_ROUNDED_RECT {
            rect: card,
            radiusX: 10.0,
            radiusY: 10.0,
        };
        let bg = to_d2d_color(if active || focused {
            tokens.selection_fill
        } else if tokens.is_dark {
            Color::rgba(255, 255, 255, 0.04)
        } else {
            Color::rgba(255, 255, 255, 0.65)
        });
        let bd = to_d2d_color(if focused {
            tokens.accent
        } else if active {
            with_alpha(tokens.accent, 0.72)
        } else {
            tokens.keycap_border
        });
        unsafe {
            brush.SetColor(&bg);
            rt.FillRoundedRectangle(&rr, brush);
            brush.SetColor(&bd);
            rt.DrawRoundedRectangle(&rr, brush, if focused || active { 1.6 } else { 0.85 }, None);
        }

        // Centered proportional 16:10 wireframe monitor icon above label (matching guz-monitor.png).
        let label_h = 24.0;
        let avail_w = (cw - 28.0).max(24.0);
        let avail_h = (ch - label_h - 18.0).max(20.0);
        let wire_w = avail_w.min(avail_h * 1.55).min(68.0);
        let wire_h = (wire_w / 1.55).min(avail_h);
        let cx = (card.left + card.right) * 0.5;
        let wire_top = card.top + ((ch - label_h) - wire_h) * 0.5 + 2.0;
        let bezel = D2D_RECT_F {
            left: cx - wire_w * 0.5,
            top: wire_top,
            right: cx + wire_w * 0.5,
            bottom: wire_top + wire_h,
        };
        let bw = (bezel.right - bezel.left).max(1.0);
        let bh = (bezel.bottom - bezel.top).max(1.0);
        let pane_fill = to_d2d_color(if active || focused {
            with_alpha(tokens.accent, 0.22)
        } else {
            with_alpha(tokens.text_muted, 0.10)
        });
        let pane_edge = to_d2d_color(if active || focused {
            tokens.accent
        } else {
            with_alpha(tokens.text_secondary, 0.65)
        });

        for &(px, py, pw, ph) in layout.panes {
            let pr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: bezel.left + px * bw + 1.0,
                    top: bezel.top + py * bh + 1.0,
                    right: bezel.left + (px + pw) * bw - 1.0,
                    bottom: bezel.top + (py + ph) * bh - 1.0,
                },
                radiusX: 2.0,
                radiusY: 2.0,
            };
            unsafe {
                brush.SetColor(&pane_fill);
                rt.FillRoundedRectangle(&pr, brush);
                brush.SetColor(&pane_edge);
                rt.DrawRoundedRectangle(&pr, brush, 1.0, None);
            }
        }

        formats.draw_text_center(
            dc,
            brush,
            &formats.subtitle,
            layout.label,
            D2D_RECT_F {
                left: card.left + 4.0,
                top: (card.bottom - label_h).max(bezel.bottom + 2.0),
                right: card.right - 4.0,
                bottom: card.bottom - 4.0,
            },
            if active || focused {
                tokens.text_primary
            } else {
                tokens.text_secondary
            },
        );
    }
}

fn draw_toggle_switch(
    rt: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    rect: D2D_RECT_F,
    enabled: bool,
    tokens: &ThemeTokens,
) {
    let h = rect.bottom - rect.top;
    let r = h * 0.5;
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: r,
        radiusY: r,
    };
    let track_c = to_d2d_color(if enabled {
        tokens.accent
    } else if tokens.is_dark {
        Color::rgba(255, 255, 255, 0.08)
    } else {
        Color::rgba(15, 23, 42, 0.08)
    });
    let border_c = to_d2d_color(if enabled {
        tokens.accent
    } else {
        tokens.keycap_border
    });
    let knob_x = if enabled {
        rect.right - r
    } else {
        rect.left + r
    };
    let knob = D2D1_ELLIPSE {
        point: Vector2 {
            x: knob_x,
            y: rect.top + r,
        },
        radiusX: r - 3.5,
        radiusY: r - 3.5,
    };
    let knob_c = to_d2d_color(if enabled {
        tokens.on_accent()
    } else if tokens.is_dark {
        Color::rgba(203, 213, 225, 0.92)
    } else {
        Color::rgba(71, 85, 105, 0.90)
    });
    unsafe {
        brush.SetColor(&track_c);
        rt.FillRoundedRectangle(&rr, brush);
        if !enabled {
            brush.SetColor(&border_c);
            rt.DrawRoundedRectangle(&rr, brush, 1.0, None);
        }
        brush.SetColor(&knob_c);
        rt.FillEllipse(&knob, brush);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    rect: D2D_RECT_F,
    label: &str,
    fill: Color,
    border: Color,
    fg: Color,
    radius: f32,
) {
    let rt: &ID2D1RenderTarget = dc;
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    };
    let f = to_d2d_color(fill);
    let b = to_d2d_color(border);
    unsafe {
        brush.SetColor(&f);
        rt.FillRoundedRectangle(&rr, brush);
        brush.SetColor(&b);
        rt.DrawRoundedRectangle(&rr, brush, 0.75, None);
    }
    formats.draw_text_center(dc, brush, &formats.badge, label, rect, fg);
}

fn draw_keycap(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    rect: D2D_RECT_F,
    key: &str,
    tokens: &ThemeTokens,
) {
    let rt: &ID2D1RenderTarget = dc;
    let rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: 5.0,
        radiusY: 5.0,
    };
    let f = to_d2d_color(tokens.keycap_fill);
    let b = to_d2d_color(tokens.keycap_border);
    unsafe {
        brush.SetColor(&f);
        rt.FillRoundedRectangle(&rr, brush);
        brush.SetColor(&b);
        rt.DrawRoundedRectangle(&rr, brush, 0.75, None);
    }
    formats.draw_text_center(dc, brush, &formats.keycap, key, rect, tokens.text_secondary);
}

#[inline]
fn draw_divider(
    rt: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x0: f32,
    x1: f32,
    y: f32,
    color: Color,
) {
    let c = to_d2d_color(color);
    unsafe {
        brush.SetColor(&c);
        rt.DrawLine(
            Vector2 { x: x0, y },
            Vector2 { x: x1, y },
            brush,
            1.0,
            None,
        );
    }
}

#[inline]
const fn inset_rect(r: D2D_RECT_F, pad_x: f32, pad_y: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left + pad_x,
        top: r.top + pad_y,
        right: r.right - pad_x,
        bottom: r.bottom - pad_y,
    }
}

#[inline]
fn clamp_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
