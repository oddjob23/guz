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
use crate::perf::PerfSnapshot;
use crate::render::HitLayout;
use crate::render::icon_atlas::{IconAtlas, draw_builtin_icon};
use crate::render::perf_hud::StackBuf;
use crate::render::surface::{to_d2d_color, with_alpha};
use crate::render::text::TextFormats;
use core::fmt::Write as _;
use windows::Foundation::Numerics::Vector2;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ELLIPSE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
    ID2D1LinearGradientBrush, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

pub const CARD_RADIUS: f32 = 16.0;
pub const SEARCH_BAR_H: f32 = 58.0;
pub const PILL_STRIP_H: f32 = 38.0;
pub const ROW_H: f32 = 52.0;
pub const FOOTER_H: f32 = 36.0;
pub const OUTER_PAD: f32 = 12.0;
pub const LIST_RATIO: f32 = 0.55;

const DEFAULT_SNAP_LAYOUTS: [LayoutOption; 4] = [
    LayoutOption {
        id: "split_50_50",
        label: "50/50 Split",
        panes: &[(0.0, 0.0, 0.5, 1.0), (0.5, 0.0, 0.5, 1.0)],
    },
    LayoutOption {
        id: "cols_3",
        label: "3-Column",
        panes: &[
            (0.0, 0.0, 0.333, 1.0),
            (0.333, 0.0, 0.334, 1.0),
            (0.667, 0.0, 0.333, 1.0),
        ],
    },
    LayoutOption {
        id: "focus_70_30",
        label: "70/30 Focus",
        panes: &[(0.0, 0.0, 0.7, 1.0), (0.7, 0.0, 0.3, 1.0)],
    },
    LayoutOption {
        id: "grid_2x2",
        label: "2x2 Grid",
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
    for cat in Category::PILLS {
        let tw = formats.measure_text_width(cat.label(), &formats.badge);
        let pill_w = (tw + 22.0).max(46.0);
        if cat == target {
            return (x, pill_w);
        }
        x += pill_w + 6.0;
        if x > max_r {
            break;
        }
    }
    (OUTER_PAD + 2.0, 46.0)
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

/// Draws the top search bar with magnifying glass icon, query text, caret, and timing pill.
pub fn draw_search_bar(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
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

    // Magnifying glass vector glyph.
    let gx = 28.0;
    let gy = SEARCH_BAR_H * 0.5 - 1.0;
    let glyph_c = to_d2d_color(if state.query.is_empty() {
        tokens.text_muted
    } else {
        tokens.accent
    });
    let lens = D2D1_ELLIPSE {
        point: Vector2 { x: gx, y: gy },
        radiusX: 7.5,
        radiusY: 7.5,
    };
    unsafe {
        brush.SetColor(&glyph_c);
        rt.DrawEllipse(&lens, brush, 1.8, stroke);
        rt.DrawLine(
            Vector2 {
                x: gx + 5.6,
                y: gy + 5.6,
            },
            Vector2 {
                x: gx + 10.5,
                y: gy + 10.5,
            },
            brush,
            1.9,
            stroke,
        );
    }

    // Reserve right-side space for query latency badge and optional status pill.
    let mut right_edge = width_dp - 16.0;
    let pill_h = 22.0;
    let pill_y = (SEARCH_BAR_H - pill_h) * 0.5;

    let mut qbuf = StackBuf::<32>::new();
    if state.query_time_us >= 1000.0 {
        let _ = write!(qbuf, "{:.1} ms", state.query_time_us / 1000.0);
    } else if state.query_time_us > 0.0 {
        let _ = write!(qbuf, "{:.0} µs", state.query_time_us);
    } else {
        let _ = write!(qbuf, "0 µs");
    }
    let qw = (formats.measure_text_width(qbuf.as_str(), &formats.keycap) + 14.0).max(46.0);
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
        qbuf.as_str(),
        tokens.keycap_fill,
        tokens.keycap_border,
        tokens.text_muted,
        6.0,
    );
    right_edge = q_rect.left - 8.0;

    if let Some(status) = state.status_badge.as_deref() {
        if !status.is_empty() {
            let sw = (formats.measure_text_width(status, &formats.badge) + 16.0).min(130.0);
            let s_rect = D2D_RECT_F {
                left: right_edge - sw,
                top: pill_y,
                right: right_edge,
                bottom: pill_y + pill_h,
            };
            draw_pill(
                dc,
                brush,
                formats,
                s_rect,
                status,
                tokens.accent_soft,
                with_alpha(tokens.accent, 0.35),
                tokens.accent,
                6.0,
            );
            right_edge = s_rect.left - 8.0;
        }
    }

    // Query text or subtle placeholder.
    let text_rect = D2D_RECT_F {
        left: 50.0,
        top: 6.0,
        right: (right_edge - 6.0).max(80.0),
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
    let pill_h = 24.0;
    let pill_y = strip_top + (PILL_STRIP_H - pill_h) * 0.5;

    // Sliding active highlight pill driven by spring physics.
    let active_rect = D2D_RECT_F {
        left: anim.category_x.value,
        top: pill_y,
        right: anim.category_x.value + anim.category_w.value.max(32.0),
        bottom: pill_y + pill_h,
    };
    let active_rr = D2D1_ROUNDED_RECT {
        rect: active_rect,
        radiusX: 12.0,
        radiusY: 12.0,
    };
    let active_bg = to_d2d_color(tokens.accent_soft);
    let active_border = to_d2d_color(with_alpha(tokens.accent, 0.34));
    unsafe {
        brush.SetColor(&active_bg);
        rt.FillRoundedRectangle(&active_rr, brush);
        brush.SetColor(&active_border);
        rt.DrawRoundedRectangle(&active_rr, brush, 1.0, None);
    }

    let mut x = OUTER_PAD + 2.0;
    let max_r = width_dp - OUTER_PAD;
    for cat in Category::PILLS {
        let tw = formats.measure_text_width(cat.label(), &formats.badge);
        let pill_w = (tw + 22.0).max(46.0);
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

        let fg = if cat == active {
            tokens.accent
        } else {
            tokens.text_secondary
        };
        formats.draw_text_center(dc, brush, &formats.badge, cat.label(), rect, fg);
        x += pill_w + 6.0;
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
    let content_top = list_top_dp(state.mode) + 4.0;
    let content_bottom = (card_h_dp - FOOTER_H - 8.0).max(content_top + 40.0);
    let split_x = ((width_dp - OUTER_PAD * 2.0) * LIST_RATIO).round() + OUTER_PAD;

    let list_rect = D2D_RECT_F {
        left: OUTER_PAD,
        top: content_top,
        right: split_x - 8.0,
        bottom: content_bottom,
    };
    let preview_rect = D2D_RECT_F {
        left: split_x + 4.0,
        top: content_top,
        right: width_dp - OUTER_PAD,
        bottom: content_bottom,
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

        // Crisp 2.5 px vertical accent bar on the left edge of the active row.
        let bar_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: sel_rect.left + 1.5,
                top: sel_rect.top + 11.0,
                right: sel_rect.left + 4.0,
                bottom: sel_rect.bottom - 11.0,
            },
            radiusX: 1.25,
            radiusY: 1.25,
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
            formats.draw_text_center(
                dc,
                brush,
                &formats.subtitle,
                expression,
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.top + 28.0,
                    right: inner.right,
                    bottom: inner.top + 48.0,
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
                    top: inner.top + 56.0,
                    right: inner.right,
                    bottom: inner.top + 106.0,
                },
                with_alpha(tokens.text_primary, alpha),
                windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_CENTER,
            );
            if let Some(b) = badge.as_deref() {
                let bw = (formats.measure_text_width(b, &formats.badge) + 20.0).clamp(48.0, 160.0);
                let cx = (inner.left + inner.right) * 0.5;
                draw_pill(
                    dc,
                    brush,
                    formats,
                    D2D_RECT_F {
                        left: cx - bw * 0.5,
                        top: inner.top + 114.0,
                        right: cx + bw * 0.5,
                        bottom: inner.top + 136.0,
                    },
                    b,
                    tokens.accent_soft,
                    with_alpha(tokens.accent, 0.34),
                    with_alpha(tokens.accent, alpha),
                    11.0,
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
                        top: inner.top + 150.0,
                        right: inner.right,
                        bottom: inner.top + 174.0,
                    },
                    with_alpha(tokens.text_muted, alpha),
                );
            }
            draw_preview_meta(dc, brush, formats, tokens, &item.preview_meta, inner.left, inner.top + 190.0, inner.right, inner.bottom - 26.0, alpha);
            formats.draw_text_center(
                dc,
                brush,
                &formats.section,
                "Press Enter to copy result",
                D2D_RECT_F {
                    left: inner.left,
                    top: inner.bottom - 22.0,
                    right: inner.right,
                    bottom: inner.bottom,
                },
                with_alpha(tokens.text_muted, alpha),
            );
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

/// Renders the `Tab` Action Drawer inside the right-hand elevated card.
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
    let inner = inset_rect(rect, 12.0, 12.0);

    let mut hdr = StackBuf::<96>::new();
    let _ = write!(hdr, "ACTIONS FOR {}", item.title);
    formats.draw_text_ellipsis(
        dc,
        brush,
        &formats.section,
        hdr.as_str(),
        D2D_RECT_F {
            left: inner.left + 4.0,
            top: inner.top,
            right: inner.right - 4.0,
            bottom: inner.top + 20.0,
        },
        tokens.text_muted,
    );
    draw_divider(rt, brush, inner.left, inner.right, inner.top + 26.0, tokens.divider);

    let row_h = 38.0;
    let mut y = inner.top + 34.0;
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
        let active_hold = hold_progress.and_then(|(hi, p)| if hi == idx { Some(p.clamp(0.0, 1.0)) } else { None });
        if is_sel || active_hold.is_some() {
            let rr = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            let bg = to_d2d_color(if is_danger {
                with_alpha(tokens.danger, 0.12)
            } else {
                tokens.selection_fill
            });
            let bd = to_d2d_color(if is_danger {
                with_alpha(tokens.danger, if active_hold.is_some() { 0.78 } else { 0.36 })
            } else {
                with_alpha(tokens.accent, 0.28)
            });
            unsafe {
                brush.SetColor(&bg);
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
                        radiusX: 8.0,
                        radiusY: 8.0,
                    };
                    let fill_c = to_d2d_color(with_alpha(tokens.danger, 0.36));
                    brush.SetColor(&fill_c);
                    rt.FillRoundedRectangle(&prog_rr, brush);
                }
                brush.SetColor(&bd);
                rt.DrawRoundedRectangle(&rr, brush, if active_hold.is_some() { 1.1 } else { 0.75 }, None);
            }
        }

        let icon_r = D2D_RECT_F {
            left: r.left + 8.0,
            top: y + 8.0,
            right: r.left + 30.0,
            bottom: y + 30.0,
        };
        draw_builtin_icon(dc, brush, stroke, act.icon, icon_r, tokens);

        let mut right = r.right - 8.0;
        if !act.shortcut.is_empty() {
            let kw = (formats.measure_text_width(act.shortcut, &formats.keycap) + 12.0).max(24.0);
            let k_rect = D2D_RECT_F {
                left: right - kw,
                top: y + 9.0,
                right: right,
                bottom: y + 29.0,
            };
            draw_keycap(dc, brush, formats, k_rect, act.shortcut, tokens);
            right = k_rect.left - 8.0;
        }

        let is_danger = act.kind == ActionKind::Remove;
        let is_warn = matches!(act.kind, ActionKind::KillProcess | ActionKind::RestartProcess);
        let mut hold_badge_buf = StackBuf::<16>::new();
        let display_badge = if let Some((_, p)) = hold_progress.filter(|(hi, _)| *hi == idx) {
            let _ = write!(hold_badge_buf, "{}%", (p.clamp(0.0, 1.0) * 100.0).round() as u32);
            Some(hold_badge_buf.as_str())
        } else {
            act.badge.as_deref()
        };

        if let Some(badge) = display_badge {
            let bw = (formats.measure_text_width(badge, &formats.badge) + 12.0).clamp(36.0, 96.0);
            let b_rect = D2D_RECT_F {
                left: right - bw,
                top: y + 9.0,
                right: right,
                bottom: y + 29.0,
            };
            draw_pill(
                dc,
                brush,
                formats,
                b_rect,
                badge,
                if is_danger {
                    with_alpha(tokens.danger, 0.18)
                } else if is_warn {
                    with_alpha(tokens.warning, 0.20)
                } else {
                    tokens.keycap_fill
                },
                if is_danger {
                    with_alpha(tokens.danger, 0.44)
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
            } else if matches!(act.kind, ActionKind::KillProcess) {
                tokens.warning
            } else {
                tokens.text_primary
            },
        );

        y += row_h + 2.0;
    }
}

/// Renders the dedicated dual-column Monitor Control dashboard (`UiMode::MonitorControl`).
#[allow(clippy::too_many_arguments)]
pub fn draw_monitor_control(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    width_dp: f32,
    card_h_dp: f32,
    hit: &mut HitLayout,
) {
    let mon = &state.monitor_status;
    let top = SEARCH_BAR_H + 12.0;
    let bottom = (card_h_dp - FOOTER_H - 10.0).max(top + 120.0);

    // Header row: monitor icon + model + live DDC/CI status badge.
    let hdr_rect = D2D_RECT_F {
        left: OUTER_PAD,
        top,
        right: width_dp - OUTER_PAD,
        bottom: top + 34.0,
    };
    draw_builtin_icon(
        dc,
        brush,
        stroke,
        crate::core::BuiltinIcon::Monitor,
        D2D_RECT_F {
            left: hdr_rect.left + 2.0,
            top: top + 2.0,
            right: hdr_rect.left + 32.0,
            bottom: top + 32.0,
        },
        tokens,
    );
    formats.draw_text(
        dc,
        brush,
        &formats.title,
        &mon.model_name,
        D2D_RECT_F {
            left: hdr_rect.left + 42.0,
            top: top,
            right: hdr_rect.right - 220.0,
            bottom: top + 20.0,
        },
        tokens.text_primary,
    );
    formats.draw_text(
        dc,
        brush,
        &formats.subtitle,
        &mon.status_text,
        D2D_RECT_F {
            left: hdr_rect.left + 42.0,
            top: top + 18.0,
            right: hdr_rect.right - 220.0,
            bottom: top + 34.0,
        },
        tokens.text_secondary,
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
    draw_pill(
        dc,
        brush,
        formats,
        D2D_RECT_F {
            left: hdr_rect.right - 96.0,
            top: top + 6.0,
            right: hdr_rect.right,
            bottom: top + 28.0,
        },
        status_lbl,
        with_alpha(status_c, 0.16),
        with_alpha(status_c, 0.36),
        status_c,
        11.0,
    );

    let body_top = top + 46.0;
    let body_bottom = bottom - 22.0;
    let col_gap = 12.0;
    let col_w = (width_dp - OUTER_PAD * 2.0 - col_gap) * 0.5;
    let left_card = D2D_RECT_F {
        left: OUTER_PAD,
        top: body_top,
        right: OUTER_PAD + col_w,
        bottom: body_bottom,
    };
    let right_card = D2D_RECT_F {
        left: left_card.right + col_gap,
        top: body_top,
        right: width_dp - OUTER_PAD,
        bottom: body_bottom,
    };

    // Left column: Brightness, Contrast, Volume tactile sliders.
    draw_elevated_card(dc, brush, left_card, 12.0, tokens);
    let li = inset_rect(left_card, 16.0, 14.0);
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        "DISPLAY LEVELS",
        D2D_RECT_F {
            left: li.left,
            top: li.top,
            right: li.right,
            bottom: li.top + 18.0,
        },
        tokens.text_muted,
    );

    let rt: &ID2D1RenderTarget = dc;
    let sliders = [
        ("Brightness", mon.brightness, 0, 100),
        ("Contrast", mon.contrast, 0, 100),
        ("Audio Volume", mon.volume, 0, 100),
    ];
    let step_y = ((li.bottom - li.top - 26.0) / 3.0).max(66.0);
    let mut sy = li.top + 28.0;
    for (i, (label, val, min, max)) in sliders.into_iter().enumerate() {
        let is_focused = state.monitor_focus == Some(i);
        if is_focused {
            let focus_box = D2D_RECT_F {
                left: li.left - 8.0,
                top: sy - 7.0,
                right: li.right + 8.0,
                bottom: sy + 52.0,
            };
            let frr = D2D1_ROUNDED_RECT {
                rect: focus_box,
                radiusX: 9.0,
                radiusY: 9.0,
            };
            let bg = to_d2d_color(tokens.selection_fill);
            let bd = to_d2d_color(with_alpha(tokens.accent, 0.72));
            let bar = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: focus_box.left + 1.0,
                    top: focus_box.top + 10.0,
                    right: focus_box.left + 4.0,
                    bottom: focus_box.bottom - 10.0,
                },
                radiusX: 1.5,
                radiusY: 1.5,
            };
            let bar_c = to_d2d_color(tokens.accent);
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&frr, brush);
                brush.SetColor(&bd);
                rt.DrawRoundedRectangle(&frr, brush, 1.25, None);
                brush.SetColor(&bar_c);
                rt.FillRoundedRectangle(&bar, brush);
            }
        }
        formats.draw_text(
            dc,
            brush,
            &formats.title,
            label,
            D2D_RECT_F {
                left: li.left,
                top: sy,
                right: li.right - 56.0,
                bottom: sy + 20.0,
            },
            if is_focused {
                tokens.accent
            } else {
                tokens.text_primary
            },
        );
        let mut vb = StackBuf::<16>::new();
        let _ = write!(vb, "{val}%");
        formats.draw_text_tabular(
            dc,
            brush,
            &formats.badge,
            vb.as_str(),
            D2D_RECT_F {
                left: li.right - 54.0,
                top: sy,
                right: li.right,
                bottom: sy + 20.0,
            },
            tokens.accent,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        );
        let tr = D2D_RECT_F {
            left: li.left,
            top: sy + 24.0,
            right: li.right,
            bottom: sy + 46.0,
        };
        let norm = (val - min) as f32 / (max - min).max(1) as f32;
        draw_slider_track(dc, brush, tr, norm, tokens);
        hit.monitor_sliders[i] = (tr, min, max);
        sy += step_y;
    }

    // Right column: Input Source, Color Preset, KVM Host, Window Snap 2x2 grid.
    draw_elevated_card(dc, brush, right_card, 12.0, tokens);
    let ri = inset_rect(right_card, 14.0, 12.0);
    let f_input = state.monitor_focus == Some(3);
    let f_preset = state.monitor_focus == Some(4);
    let f_kvm = state.monitor_focus == Some(5);
    let f_layout = state.monitor_focus == Some(6);

    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_input { "▸ INPUT SOURCE" } else { "INPUT SOURCE" },
        D2D_RECT_F {
            left: ri.left,
            top: ri.top,
            right: ri.right,
            bottom: ri.top + 15.0,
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
            left: ri.left,
            top: ri.top + 18.0,
            right: ri.right,
            bottom: ri.top + 44.0,
        },
        &mut hit.monitor_inputs,
    );

    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_preset { "▸ COLOR PRESET" } else { "COLOR PRESET" },
        D2D_RECT_F {
            left: ri.left,
            top: ri.top + 52.0,
            right: ri.right,
            bottom: ri.top + 67.0,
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
            left: ri.left,
            top: ri.top + 70.0,
            right: ri.right,
            bottom: ri.top + 96.0,
        },
        &mut hit.monitor_presets,
    );

    // KVM host row.
    let kvm_y = ri.top + 106.0;
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_kvm { "▸ KVM HOST" } else { "KVM HOST" },
        D2D_RECT_F {
            left: ri.left,
            top: kvm_y,
            right: ri.left + 92.0,
            bottom: kvm_y + 24.0,
        },
        if f_kvm { tokens.accent } else { tokens.text_muted },
    );
    let kvm_w = 78.0;
    let kvm_right = ri.right;
    for (idx, lbl) in [(0usize, "Host 1"), (1usize, "Host 2")] {
        let kx = kvm_right - kvm_w * ((2 - idx) as f32) - (if idx == 0 { 6.0 } else { 0.0 });
        let kr = D2D_RECT_F {
            left: kx,
            top: kvm_y,
            right: kx + kvm_w,
            bottom: kvm_y + 24.0,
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
                tokens.accent_soft
            } else {
                tokens.keycap_fill
            },
            if focused {
                tokens.accent
            } else if active {
                with_alpha(tokens.accent, 0.40)
            } else {
                tokens.keycap_border
            },
            if active || focused {
                tokens.accent
            } else {
                tokens.text_secondary
            },
            8.0,
        );
        if focused {
            let rr = D2D1_ROUNDED_RECT {
                rect: kr,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            let fc = to_d2d_color(tokens.accent);
            unsafe {
                brush.SetColor(&fc);
                rt.DrawRoundedRectangle(&rr, brush, 1.4, None);
            }
        }
    }

    // Window Snap 2x2 wireframe cards.
    let snap_label_y = kvm_y + 32.0;
    formats.draw_text(
        dc,
        brush,
        &formats.section,
        if f_layout { "▸ WINDOW SNAP" } else { "WINDOW SNAP" },
        D2D_RECT_F {
            left: ri.left,
            top: snap_label_y,
            right: ri.right,
            bottom: snap_label_y + 15.0,
        },
        if f_layout { tokens.accent } else { tokens.text_muted },
    );
    let snap_rect = D2D_RECT_F {
        left: ri.left,
        top: snap_label_y + 18.0,
        right: ri.right,
        bottom: ri.bottom,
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

    // Subtle footprint footer line above keycap bar.
    formats.draw_text(
        dc,
        brush,
        &formats.mono_hud,
        "DDC/CI · Win32 DXVA2 · 0.0% idle CPU",
        D2D_RECT_F {
            left: OUTER_PAD + 4.0,
            top: body_bottom + 4.0,
            right: width_dp - OUTER_PAD,
            bottom: bottom,
        },
        tokens.text_muted,
    );
}

/// Renders the clean Settings & Plugins view (`UiMode::Settings`).
#[allow(clippy::too_many_arguments)]
pub fn draw_settings(
    dc: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    tokens: &ThemeTokens,
    state: &UiState,
    perf: &PerfSnapshot,
    width_dp: f32,
    card_h_dp: f32,
    hit: &mut HitLayout,
) {
    let rt: &ID2D1RenderTarget = dc;
    let top = SEARCH_BAR_H + 12.0;
    let bottom = (card_h_dp - FOOTER_H - 12.0).max(top + 80.0);

    // Header badge strip: Hotkey, Backdrop, Theme, live RAM / CPU.
    let mut x = OUTER_PAD;
    let backdrop = if state.use_acrylic { "Acrylic" } else { "Mica" };
    let theme = if state.is_dark { "Dark" } else { "Light" };
    for label in [state.hotkey_label.as_str(), backdrop, theme] {
        let pw = (formats.measure_text_width(label, &formats.badge) + 18.0).max(52.0);
        draw_pill(
            dc,
            brush,
            formats,
            D2D_RECT_F {
                left: x,
                top,
                right: x + pw,
                bottom: top + 24.0,
            },
            label,
            tokens.keycap_fill,
            tokens.keycap_border,
            tokens.text_primary,
            7.0,
        );
        x += pw + 8.0;
    }

    let mut stat = StackBuf::<48>::new();
    let _ = write!(stat, "{:.1} MB · {:.1}% CPU", perf.working_set_mb, perf.cpu_percent);
    let sw = (formats.measure_text_width(stat.as_str(), &formats.mono_hud) + 18.0).max(118.0);
    draw_pill(
        dc,
        brush,
        formats,
        D2D_RECT_F {
            left: (width_dp - OUTER_PAD - sw).max(x + 8.0),
            top,
            right: width_dp - OUTER_PAD,
            bottom: top + 24.0,
        },
        stat.as_str(),
        tokens.accent_soft,
        with_alpha(tokens.accent, 0.30),
        tokens.accent,
        7.0,
    );

    formats.draw_text(
        dc,
        brush,
        &formats.section,
        "PLUGINS & HOTKEY GUARD",
        D2D_RECT_F {
            left: OUTER_PAD + 2.0,
            top: top + 36.0,
            right: width_dp - OUTER_PAD,
            bottom: top + 54.0,
        },
        tokens.text_muted,
    );

    let list_rect = D2D_RECT_F {
        left: OUTER_PAD,
        top: top + 58.0,
        right: width_dp - OUTER_PAD,
        bottom,
    };
    draw_elevated_card(dc, brush, list_rect, 12.0, tokens);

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

    let compact_rows = state.plugin_toggles.len() > 5;
    let row_h = if compact_rows { 46.0 } else { 56.0 };
    let title_top_off = if compact_rows { 5.0 } else { 8.0 };
    let title_bot_off = if compact_rows { 23.0 } else { 28.0 };
    let sub_top_off = if compact_rows { 23.0 } else { 28.0 };
    let sub_bot_off = if compact_rows { 41.0 } else { 48.0 };
    let lbl_top_off = (row_h - 20.0) * 0.5;
    let mut y = list_rect.top + 6.0;
    for (idx, plugin) in state.plugin_toggles.iter().enumerate() {
        if y + row_h > list_rect.bottom {
            break;
        }
        let r = D2D_RECT_F {
            left: list_rect.left + 14.0,
            top: y,
            right: list_rect.right - 14.0,
            bottom: y + row_h,
        };
        let is_sel = idx == state.selected_index;
        if is_sel {
            let hi = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: list_rect.left + 6.0,
                    top: y + 2.0,
                    right: list_rect.right - 6.0,
                    bottom: y + row_h - 2.0,
                },
                radiusX: 8.0,
                radiusY: 8.0,
            };
            let bg = to_d2d_color(tokens.selection_fill);
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&hi, brush);
            }
        }

        formats.draw_text_ellipsis(
            dc,
            brush,
            &formats.title,
            plugin.name,
            D2D_RECT_F {
                left: r.left,
                top: y + title_top_off,
                right: r.right - 84.0,
                bottom: y + title_bot_off,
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
                top: y + sub_top_off,
                right: r.right - 84.0,
                bottom: y + sub_bot_off,
            },
            tokens.text_secondary,
        );

        // Tactile ON/OFF pill toggle switch.
        let sw_rect = D2D_RECT_F {
            left: r.right - 44.0,
            top: y + (row_h - 22.0) * 0.5,
            right: r.right,
            bottom: y + (row_h + 22.0) * 0.5,
        };
        let row_hit = D2D_RECT_F {
            left: list_rect.left + 6.0,
            top: y + 2.0,
            right: list_rect.right - 6.0,
            bottom: y + row_h - 2.0,
        };
        hit.plugin_toggles.push((idx, row_hit));
        draw_toggle_switch(rt, brush, sw_rect, plugin.enabled, tokens);

        let state_lbl = if plugin.enabled { "ON" } else { "OFF" };
        formats.draw_text_right(
            dc,
            brush,
            &formats.keycap,
            state_lbl,
            D2D_RECT_F {
                left: sw_rect.left - 34.0,
                top: y + lbl_top_off,
                right: sw_rect.left - 6.0,
                bottom: y + lbl_top_off + 20.0,
            },
            if plugin.enabled {
                tokens.accent
            } else {
                tokens.text_muted
            },
        );

        if idx + 1 < state.plugin_toggles.len() && y + row_h + 4.0 < list_rect.bottom {
            draw_divider(rt, brush, r.left, r.right, y + row_h, tokens.divider);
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

    let items: &[(&str, &str)] = match state.mode {
        UiMode::ActionDrawer => &[("↵", "Run"), ("Tab", "Back"), ("Esc", "Close")],
        UiMode::MonitorControl => &[("Tab/↑↓", "Focus"), ("←/→", "Adjust"), ("↵", "Apply"), ("Esc", "Back")],
        UiMode::Settings => &[("Space", "Toggle"), ("Ctrl+,", "Settings"), ("Esc", "Clear")],
        _ => &[("↵", "Open"), ("←/→", "Filter"), ("Tab", "Actions"), ("Esc", "Close")],
    };

    let mut x = 14.0;
    let cy = fy + FOOTER_H * 0.5;
    for &(key, label) in items {
        let kw = (formats.measure_text_width(key, &formats.keycap) + 10.0).max(20.0);
        let k_rect = D2D_RECT_F {
            left: x,
            top: cy - 9.5,
            right: x + kw,
            bottom: cy + 9.5,
        };
        draw_keycap(dc, brush, formats, k_rect, key, tokens);
        x = k_rect.right + 5.0;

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
        x += lw + 12.0;
    }

    // Right side: transient toast pill or Ctrl+Shift+P HUD hint.
    let right_end = width_dp - 14.0;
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
    } else {
        let hud_lbl = "HUD";
        let lw = formats.measure_text_width(hud_lbl, &formats.subtitle) + 2.0;
        let kw = (formats.measure_text_width("Ctrl+Shift+P", &formats.keycap) + 10.0).max(68.0);
        let k_rect = D2D_RECT_F {
            left: right_end - lw - 6.0 - kw,
            top: cy - 9.5,
            right: right_end - lw - 6.0,
            bottom: cy + 9.5,
        };
        draw_keycap(dc, brush, formats, k_rect, "Ctrl+Shift+P", tokens);
        formats.draw_text(
            dc,
            brush,
            &formats.subtitle,
            hud_lbl,
            D2D_RECT_F {
                left: right_end - lw,
                top: fy,
                right: right_end,
                bottom: card_h_dp,
            },
            tokens.text_muted,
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
    let track_h = 6.0;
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
        Color::rgba(255, 255, 255, 0.14)
    } else {
        Color::rgba(15, 23, 42, 0.12)
    });
    let acc_c = to_d2d_color(tokens.accent);
    let thumb_fill = to_d2d_color(Color::rgba(255, 255, 255, 1.0));
    let thumb_outer = D2D1_ELLIPSE {
        point: Vector2 { x: fill_x, y: cy },
        radiusX: 8.0,
        radiusY: 8.0,
    };
    let thumb_inner = D2D1_ELLIPSE {
        point: Vector2 { x: fill_x, y: cy },
        radiusX: 5.2,
        radiusY: 5.2,
    };

    unsafe {
        brush.SetColor(&bg_c);
        rt.FillRoundedRectangle(&bg_rr, brush);
        brush.SetColor(&acc_c);
        rt.FillRoundedRectangle(&fg_rr, brush);
        rt.FillEllipse(&thumb_outer, brush);
        brush.SetColor(&thumb_fill);
        rt.FillEllipse(&thumb_inner, brush);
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
        radiusX: 8.0,
        radiusY: 8.0,
    };
    let outer_bg = to_d2d_color(tokens.keycap_fill);
    let outer_bd = to_d2d_color(if focused_index.is_some() {
        with_alpha(tokens.accent, 0.55)
    } else {
        tokens.divider
    });
    unsafe {
        brush.SetColor(&outer_bg);
        rt.FillRoundedRectangle(&outer_rr, brush);
        brush.SetColor(&outer_bd);
        rt.DrawRoundedRectangle(&outer_rr, brush, if focused_index.is_some() { 1.1 } else { 0.75 }, None);
    }

    let pad = 2.5;
    let cell_w = ((rect.right - rect.left) - pad * 2.0) / (options.len() as f32);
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
                radiusX: 6.0,
                radiusY: 6.0,
            };
            let bg = to_d2d_color(if is_pending {
                with_alpha(tokens.warning, 0.18)
            } else if is_active {
                tokens.accent_soft
            } else {
                Color::rgba(255, 255, 255, if tokens.is_dark { 0.06 } else { 0.45 })
            });
            let bd = to_d2d_color(if is_focused {
                tokens.accent
            } else if is_pending {
                with_alpha(tokens.warning, 0.55)
            } else {
                with_alpha(tokens.accent, 0.36)
            });
            unsafe {
                brush.SetColor(&bg);
                rt.FillRoundedRectangle(&rr, brush);
                brush.SetColor(&bd);
                rt.DrawRoundedRectangle(&rr, brush, if is_focused { 1.4 } else { 0.75 }, None);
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
            } else if is_active || is_focused {
                tokens.accent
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
    let gap = 8.0;
    let cols = 2usize;
    let rows = 2usize;
    let cw = ((rect.right - rect.left) - gap).max(20.0) / cols as f32;
    let ch = ((rect.bottom - rect.top) - gap).max(20.0) / rows as f32;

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
            radiusX: 8.0,
            radiusY: 8.0,
        };
        let bg = to_d2d_color(if active || focused {
            tokens.accent_soft
        } else {
            tokens.keycap_fill
        });
        let bd = to_d2d_color(if focused {
            tokens.accent
        } else if active {
            with_alpha(tokens.accent, 0.55)
        } else {
            tokens.divider
        });
        unsafe {
            brush.SetColor(&bg);
            rt.FillRoundedRectangle(&rr, brush);
            brush.SetColor(&bd);
            rt.DrawRoundedRectangle(&rr, brush, if focused { 1.75 } else if active { 1.25 } else { 0.75 }, None);
        }

        // Minimalist wireframe monitor panes with generous vertical aspect ratio.
        let bezel = D2D_RECT_F {
            left: card.left + 10.0,
            top: card.top + 8.0,
            right: card.right - 10.0,
            bottom: (card.bottom - 24.0).max(card.top + 36.0),
        };
        let bw = (bezel.right - bezel.left).max(1.0);
        let bh = (bezel.bottom - bezel.top).max(1.0);
        let pane_fill = to_d2d_color(if active {
            with_alpha(tokens.accent, 0.30)
        } else {
            with_alpha(tokens.text_muted, 0.14)
        });
        let pane_edge = to_d2d_color(if active {
            tokens.accent
        } else {
            with_alpha(tokens.text_muted, 0.45)
        });

        for &(px, py, pw, ph) in layout.panes {
            let pr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: bezel.left + px * bw + 1.5,
                    top: bezel.top + py * bh + 1.5,
                    right: bezel.left + (px + pw) * bw - 1.5,
                    bottom: bezel.top + (py + ph) * bh - 1.5,
                },
                radiusX: 2.5,
                radiusY: 2.5,
            };
            unsafe {
                brush.SetColor(&pane_fill);
                rt.FillRoundedRectangle(&pr, brush);
                brush.SetColor(&pane_edge);
                rt.DrawRoundedRectangle(&pr, brush, 0.9, None);
            }
        }

        formats.draw_text_center(
            dc,
            brush,
            &formats.keycap,
            layout.label,
            D2D_RECT_F {
                left: card.left + 4.0,
                top: (card.bottom - 20.0).max(bezel.bottom + 2.0),
                right: card.right - 4.0,
                bottom: card.bottom - 4.0,
            },
            if active {
                tokens.accent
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
        Color::rgba(255, 255, 255, 0.14)
    } else {
        Color::rgba(15, 23, 42, 0.14)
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
        radiusX: r - 3.0,
        radiusY: r - 3.0,
    };
    let knob_c = to_d2d_color(Color::rgba(255, 255, 255, 1.0));
    unsafe {
        brush.SetColor(&track_c);
        rt.FillRoundedRectangle(&rr, brush);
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
