//! Hardware-accelerated Direct2D + DirectWrite + DirectComposition renderer facade.

#![allow(dead_code)]

pub mod components;
pub mod icon_atlas;
pub mod perf_hud;
pub mod surface;
pub mod text;

use crate::animate::AnimationState;
use crate::core::{Category, UiMode, UiState};
use crate::perf::{PerfSnapshot, SPARKLINE_LEN};
use crate::render::components::{
    ROW_H, compute_category_pill_rect, draw_card_shell, draw_category_strip, draw_footer,
    draw_monitor_control, draw_search_bar, draw_search_body, draw_settings,
};
use crate::render::icon_atlas::IconAtlas;
use crate::render::perf_hud::draw_perf_hud;
use crate::render::surface::D2DSurface;
use crate::render::text::TextFormats;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::core::Result;

/// Retained hit-test regions emitted during `render_frame` so mouse input never
/// duplicates layout math. Calling `clear()` preserves heap capacity across frames.
#[derive(Debug, Default)]
pub struct HitLayout {
    pub search_bar: D2D_RECT_F,
    pub category_pills: Vec<(Category, D2D_RECT_F)>,
    pub result_rows: Vec<(usize, D2D_RECT_F)>,
    pub action_rows: Vec<(usize, D2D_RECT_F)>,
    pub option_pills: Vec<(usize, D2D_RECT_F)>,
    pub preview_cta: Option<D2D_RECT_F>,
    pub active_slider: Option<D2D_RECT_F>,
    pub monitor_sliders: [(D2D_RECT_F, i32, i32); 3],
    pub monitor_inputs: Vec<(usize, D2D_RECT_F)>,
    pub monitor_presets: Vec<(usize, D2D_RECT_F)>,
    pub monitor_kvm: [D2D_RECT_F; 2],
    pub monitor_layouts: Vec<(usize, D2D_RECT_F)>,
    pub plugin_toggles: Vec<(usize, D2D_RECT_F)>,
}

impl HitLayout {
    pub fn clear(&mut self) {
        self.search_bar = D2D_RECT_F::default();
        self.category_pills.clear();
        self.result_rows.clear();
        self.action_rows.clear();
        self.option_pills.clear();
        self.preview_cta = None;
        self.active_slider = None;
        self.monitor_sliders = [(D2D_RECT_F::default(), 0, 100); 3];
        self.monitor_inputs.clear();
        self.monitor_presets.clear();
        self.monitor_kvm = [D2D_RECT_F::default(); 2];
        self.monitor_layouts.clear();
        self.plugin_toggles.clear();
    }

    #[inline]
    pub fn contains(r: D2D_RECT_F, x_dp: f32, y_dp: f32) -> bool {
        x_dp >= r.left && x_dp <= r.right && y_dp >= r.top && y_dp <= r.bottom
    }

    pub fn hit_category(&self, x_dp: f32, y_dp: f32) -> Option<Category> {
        self.category_pills
            .iter()
            .find(|(_, r)| Self::contains(*r, x_dp, y_dp))
            .map(|(c, _)| *c)
    }

    pub fn hit_result(&self, x_dp: f32, y_dp: f32) -> Option<usize> {
        self.result_rows
            .iter()
            .find(|(_, r)| Self::contains(*r, x_dp, y_dp))
            .map(|(i, _)| *i)
    }

    pub fn hit_action(&self, x_dp: f32, y_dp: f32) -> Option<usize> {
        self.action_rows
            .iter()
            .find(|(_, r)| Self::contains(*r, x_dp, y_dp))
            .map(|(i, _)| *i)
    }

    pub fn hit_option(&self, x_dp: f32, y_dp: f32) -> Option<usize> {
        self.option_pills
            .iter()
            .find(|(_, r)| Self::contains(*r, x_dp, y_dp))
            .map(|(i, _)| *i)
    }

    pub fn hit_plugin_toggle(&self, x_dp: f32, y_dp: f32) -> Option<usize> {
        self.plugin_toggles
            .iter()
            .find(|(_, r)| Self::contains(*r, x_dp, y_dp))
            .map(|(i, _)| *i)
    }

    /// Returns `(slider_index, normalized_0_to_1)` if `(x_dp, y_dp)` hits a monitor slider.
    pub fn hit_monitor_slider(&self, x_dp: f32, y_dp: f32) -> Option<(usize, f32)> {
        for (idx, (r, _, _)) in self.monitor_sliders.iter().enumerate() {
            if Self::contains(*r, x_dp, y_dp) && r.right > r.left + 16.0 {
                let t = ((x_dp - (r.left + 8.0)) / (r.right - r.left - 16.0)).clamp(0.0, 1.0);
                return Some((idx, t));
            }
        }
        None
    }
}

/// Top-level renderer owning Direct2D, DirectWrite, DirectComposition, icon atlas, and springs.
pub struct Renderer {
    surface: D2DSurface,
    hwnd: HWND,
    formats: TextFormats,
    atlas: IconAtlas,
    pub anim: AnimationState,
    target_hz: f32,
    width_dp: f32,
    height_dp: f32,
    last_mode: UiMode,
    last_selected: usize,
    last_category: Category,
    sparkline_scratch: [f32; SPARKLINE_LEN],
    synthetic_hit: HitLayout,
}

impl Renderer {
    pub fn new(
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        dpi_scale: f32,
        target_hz: f32,
    ) -> Result<Self> {
        let surface = D2DSurface::new(hwnd, width_px, height_px, dpi_scale)?;
        let formats = TextFormats::new()?;
        let scale = surface.dpi_scale();
        let width_dp = surface.width_px() as f32 / scale;
        let height_dp = surface.height_px() as f32 / scale;

        let mut anim = AnimationState::new();
        anim.window_height.snap(UiMode::Compact.target_height_dp());
        let (cx, cw) = compute_category_pill_rect(&formats, Category::All, width_dp);
        anim.set_category_rect(cx, cw);

        Ok(Self {
            surface,
            hwnd,
            formats,
            atlas: IconAtlas::new(),
            anim,
            target_hz: target_hz.max(30.0),
            width_dp,
            height_dp,
            last_mode: UiMode::Compact,
            last_selected: 0,
            last_category: Category::All,
            sparkline_scratch: [0.0; SPARKLINE_LEN],
            synthetic_hit: HitLayout::default(),
        })
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi_scale: f32) -> Result<()> {
        let scale = if dpi_scale.is_finite() && dpi_scale > 0.25 {
            dpi_scale
        } else {
            self.surface.dpi_scale()
        };
        let dpi_changed = (scale - self.surface.dpi_scale()).abs() >= 0.001;
        let max_h_dp = UiMode::MonitorControl
            .target_height_dp()
            .max(UiMode::Settings.target_height_dp());
        let max_h_px = (max_h_dp * scale).round().max(1.0) as u32;
        let cap_h_px = if height_px > self.surface.height_px() || dpi_changed {
            height_px.max(if height_px > (80.0 * scale) as u32 { max_h_px } else { height_px })
        } else {
            height_px
        };
        self.surface.resize(width_px, cap_h_px, scale)?;
        let actual_scale = self.surface.dpi_scale();
        self.width_dp = self.surface.width_px() as f32 / actual_scale;
        self.height_dp = self.surface.height_px() as f32 / actual_scale;
        Ok(())
    }

    #[inline]
    pub fn surface_size_px(&self) -> (u32, u32) {
        (self.surface.width_px(), self.surface.height_px())
    }

    #[inline]
    pub fn surface_dpi_scale(&self) -> f32 {
        self.surface.dpi_scale()
    }

    #[inline]
    pub fn set_target_hz(&mut self, hz: f32) {
        if hz.is_finite() && hz >= 30.0 {
            self.target_hz = hz;
        }
    }

    #[inline]
    pub fn has_icon(&self, key: &str) -> bool {
        self.atlas.contains(key)
    }

    pub fn upload_icon(&mut self, key: &str, w: u32, h: u32, premul_bgra: &[u8]) -> (bool, bool) {
        let (slot, evicted) =
            self.atlas
                .insert_bgra(self.surface.device_context(), key, w, h, premul_bgra);
        (slot.is_some(), evicted)
    }

    pub fn clear_text_caches(&self) {
        self.formats.clear_caches();
    }

    pub fn begin_open(&mut self) {
        self.anim.begin_open();
    }

    pub fn begin_close(&mut self) {
        self.anim.begin_close();
    }

    #[inline]
    pub fn wait_for_frame_latency(&self, timeout_ms: u32) {
        self.surface.wait_for_frame_latency(timeout_ms);
    }

    #[inline]
    pub fn is_animating(&self) -> bool {
        self.anim.is_animating()
    }

    #[inline]
    pub fn is_closing(&self) -> bool {
        self.anim.closing
    }

    #[inline]
    pub fn current_animated_height_dp(&self) -> f32 {
        self.anim.window_height.value.clamp(48.0, self.height_dp.max(48.0))
    }

    #[inline]
    pub fn snap_height_dp(&mut self, h_dp: f32) {
        self.anim.window_height.snap(h_dp.clamp(48.0, self.height_dp.max(48.0)));
    }

    pub fn refresh_reduced_motion(&mut self) {
        self.anim.refresh_reduced_motion();
    }

    /// Renders and presents one frame at native refresh rate (`D2DSurface` guarantees
    /// exact 1:1 waitable latency-token pairing even when the caller pre-waited).
    pub fn render_frame(
        &mut self,
        state: &UiState,
        perf: &PerfSnapshot,
        sparkline: &[f32; SPARKLINE_LEN],
        hit_layout: &mut HitLayout,
    ) -> bool {
        self.surface.wait_for_frame_latency(16);
        if state.show_perf_hud {
            self.sparkline_scratch.copy_from_slice(sparkline);
        }
        self.render_internal(state, perf, hit_layout, 1)
    }

    /// Renders and presents Frame 0 with `sync_interval = 0` immediately before `SWP_SHOWWINDOW`
    /// so DWM's first visible composition pass never flashes a stale previous-session frame.
    pub fn present_initial_frame(
        &mut self,
        state: &UiState,
        perf: &PerfSnapshot,
        sparkline: &[f32; SPARKLINE_LEN],
        hit_layout: &mut HitLayout,
    ) -> bool {
        self.surface.wait_for_frame_latency(16);
        if state.show_perf_hud {
            self.sparkline_scratch.copy_from_slice(sparkline);
        }
        self.render_internal(state, perf, hit_layout, 0)
    }

    /// Draws and presents an uncapped synthetic frame (including Perf HUD) for `--perf-smoke`.
    pub fn draw_synthetic_perf_frame(
        &mut self,
        state: &UiState,
        perf: &PerfSnapshot,
        sparkline: &[f32; SPARKLINE_LEN],
    ) {
        if state.show_perf_hud {
            self.sparkline_scratch.copy_from_slice(sparkline);
        }
        let mut hit = core::mem::take(&mut self.synthetic_hit);
        let _ = self.render_internal(state, perf, &mut hit, 0);
        self.synthetic_hit = hit;
    }

    /// Pre-warms D3D11/D2D1/DirectWrite pipelines while the overlay HWND is still hidden
    /// so the user's first `Alt+Space` wake hits warm GPU shaders and glyph caches.
    pub fn warmup_pipeline(
        &mut self,
        state: &UiState,
        perf: &PerfSnapshot,
        sparkline: &[f32; SPARKLINE_LEN],
    ) {
        self.surface.wait_for_frame_latency(16);
        if state.show_perf_hud {
            self.sparkline_scratch.copy_from_slice(sparkline);
        }
        let mut hit = core::mem::take(&mut self.synthetic_hit);
        let _ = self.render_internal(state, perf, &mut hit, 0);
        self.synthetic_hit = hit;
        self.anim.pause_clock();
    }

    fn render_internal(
        &mut self,
        state: &UiState,
        perf: &PerfSnapshot,
        hit_layout: &mut HitLayout,
        sync_interval: u32,
    ) -> bool {
        hit_layout.clear();

        // Sync spring targets from the latest UiState snapshot.
        let target_h = state.mode.target_height_dp().min(self.height_dp.max(58.0));
        self.anim.set_target_height(target_h);

        if state.selected_index != self.last_selected || state.mode != self.last_mode {
            self.anim.trigger_preview_fade();
            self.last_selected = state.selected_index;
            self.last_mode = state.mode;
        }

        let sel_rel_row = state.selected_index.saturating_sub(state.scroll_offset);
        self.anim.set_selection_y((sel_rel_row as f32) * ROW_H);

        let effective_category = if state.mode == UiMode::MonitorControl {
            Category::Monitor
        } else {
            state.active_category
        };
        if effective_category != self.last_category || !self.anim.is_animating() {
            let (cx, cw) =
                compute_category_pill_rect(&self.formats, effective_category, self.width_dp);
            self.anim.set_category_rect(cx, cw);
            self.last_category = effective_category;
        }

        let animating = self.anim.step_qpc();
        if !animating {
            self.anim.pause_clock();
        }

        let scale = self.surface.dpi_scale();
        let card_h_dp = self.anim.window_height.value.clamp(48.0, self.height_dp.max(48.0));
        let center_x_px = self.surface.width_px() as f32 * 0.5;
        let center_y_px = (card_h_dp * scale) * 0.5;

        self.surface.set_visual_transform(
            self.anim.open_scale.value,
            self.anim.open_y.value,
            self.anim.open_opacity.value,
            center_x_px,
            center_y_px,
        );

        let tokens = state.theme_tokens;
        let width_dp = self.width_dp;

        let border_brush = self.surface.border_brush(state.is_dark, card_h_dp).clone();
        let dc = self.surface.begin_draw();
        let brush = self.surface.brush();
        let stroke = self.surface.round_stroke();
        let sparkle = self.surface.sparkle_geo();

        draw_card_shell(dc, brush, &border_brush, &tokens, width_dp, card_h_dp);

        let show_body = state.mode != UiMode::Compact && card_h_dp > 150.0;
        draw_search_bar(
            dc,
            brush,
            stroke,
            sparkle,
            &self.formats,
            &tokens,
            state,
            width_dp,
            show_body,
            hit_layout,
        );

        if show_body {
            match state.mode {
                UiMode::Compact => {}
                UiMode::Search | UiMode::ActionDrawer | UiMode::Clipboard => {
                    draw_category_strip(
                        dc,
                        brush,
                        &self.formats,
                        &tokens,
                        effective_category,
                        &self.anim,
                        width_dp,
                        hit_layout,
                    );
                    draw_search_body(
                        dc,
                        brush,
                        stroke,
                        &self.formats,
                        &self.atlas,
                        &tokens,
                        state,
                        &self.anim,
                        width_dp,
                        card_h_dp,
                        hit_layout,
                    );
                }
                UiMode::MonitorControl => {
                    draw_category_strip(
                        dc,
                        brush,
                        &self.formats,
                        &tokens,
                        Category::Monitor,
                        &self.anim,
                        width_dp,
                        hit_layout,
                    );
                    draw_monitor_control(
                        dc,
                        brush,
                        stroke,
                        &self.formats,
                        &tokens,
                        state,
                        width_dp,
                        card_h_dp,
                        hit_layout,
                    );
                }
                UiMode::Settings => {
                    draw_settings(
                        dc,
                        brush,
                        &self.formats,
                        &tokens,
                        state,
                        perf,
                        width_dp,
                        card_h_dp,
                        hit_layout,
                    );
                }
            }

            draw_footer(
                dc,
                brush,
                &self.formats,
                &tokens,
                state,
                width_dp,
                card_h_dp,
            );
        }

        if state.show_perf_hud {
            draw_perf_hud(
                dc,
                brush,
                &self.formats,
                &tokens,
                state.mode,
                perf,
                &self.sparkline_scratch,
                width_dp,
                card_h_dp,
            );
        }

        if let Err(err) = self.surface.end_draw_and_present(sync_interval) {
            let hr = err.code().0 as u32;
            const D2DERR_RECREATE_TARGET: u32 = 0x8899_000C;
            const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;
            const DXGI_ERROR_DEVICE_RESET: u32 = 0x887A_0007;
            if matches!(
                hr,
                D2DERR_RECREATE_TARGET | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
            ) {
                let w = self.surface.width_px();
                let h = self.surface.height_px();
                let scale = self.surface.dpi_scale();
                if let Ok(rebuilt) = D2DSurface::new(self.hwnd, w, h, scale) {
                    self.atlas = IconAtlas::new();
                    self.surface = rebuilt;
                }
            }
        }
        animating
    }
}
