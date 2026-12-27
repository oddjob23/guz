//! 120 Hz spring animation coordinator respecting Windows reduced-motion settings.

#![allow(dead_code)]

pub mod spring;

pub use spring::Spring;

use crate::perf::{qpc_frequency, qpc_now_ticks};
use windows::core::BOOL;
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

const MIN_DT_S: f32 = 0.001;
const MAX_DT_S: f32 = 0.033;

/// Returns `true` when Windows "Animation effects" (client-area animations) are disabled.
pub fn reduced_motion_enabled() -> bool {
    let mut client_area_anim = BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut client_area_anim as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() {
        !client_area_anim.as_bool()
    } else {
        false
    }
}

/// Complete set of active springs driving compositor transforms and Direct2D layout.
pub struct AnimationState {
    pub open_scale: Spring,
    pub open_y: Spring,
    pub open_opacity: Spring,
    pub selection_y: Spring,
    pub window_height: Spring,
    pub category_x: Spring,
    pub category_w: Spring,
    pub preview_opacity: Spring,
    pub closing: bool,
    pub reduced_motion: bool,
    selection_initialized: bool,
    category_initialized: bool,
    last_qpc_tick: i64,
    qpc_freq: f64,
}

impl Default for AnimationState {
    fn default() -> Self {
        Self::new()
    }
}

impl AnimationState {
    pub fn new() -> Self {
        Self {
            open_scale: Spring::open_scale(),
            open_y: Spring::open_y(),
            open_opacity: Spring::open_opacity(),
            selection_y: Spring::selection_pill(),
            window_height: Spring::window_height(),
            category_x: Spring::category_pill(),
            category_w: Spring::category_pill(),
            preview_opacity: Spring::preview_fade(),
            closing: false,
            reduced_motion: reduced_motion_enabled(),
            selection_initialized: false,
            category_initialized: false,
            last_qpc_tick: 0,
            qpc_freq: qpc_frequency(),
        }
    }

    pub fn refresh_reduced_motion(&mut self) {
        self.reduced_motion = reduced_motion_enabled();
    }

    /// Triggers the overlay open animation (subtle scale + drop + opacity fade).
    pub fn begin_open(&mut self) {
        self.closing = false;
        self.reduced_motion = reduced_motion_enabled();
        self.last_qpc_tick = 0;
        self.selection_initialized = false;
        self.category_initialized = false;

        if self.reduced_motion {
            self.open_scale.snap(1.0);
            self.open_y.snap(0.0);
            self.open_opacity.snap(1.0);
            self.preview_opacity.snap(1.0);
        } else {
            self.open_scale.snap(0.962);
            self.open_scale.set_target(1.0);
            self.open_y.snap(-10.0);
            self.open_y.set_target(0.0);
            self.open_opacity.snap(0.0);
            self.open_opacity.set_target(1.0);
            self.preview_opacity.snap(1.0);
        }
    }

    /// Triggers the overlay dismiss animation.
    pub fn begin_close(&mut self) {
        self.closing = true;
        self.last_qpc_tick = 0;

        if self.reduced_motion {
            self.open_scale.snap(1.0);
            self.open_y.snap(0.0);
            self.open_opacity.snap(0.0);
        } else {
            self.open_scale.set_target(0.97);
            self.open_y.set_target(-6.0);
            self.open_opacity.set_target(0.0);
        }
    }

    pub fn set_target_height(&mut self, dp: f32) {
        if self.reduced_motion {
            self.window_height.snap(dp);
        } else {
            self.window_height.set_target(dp);
        }
    }

    pub fn set_selection_y(&mut self, dp: f32) {
        if !self.selection_initialized || self.reduced_motion {
            self.selection_y.snap(dp);
            self.selection_initialized = true;
        } else {
            self.selection_y.set_target(dp);
        }
    }

    pub fn set_category_rect(&mut self, x: f32, w: f32) {
        if !self.category_initialized || self.reduced_motion {
            self.category_x.snap(x);
            self.category_w.snap(w);
            self.category_initialized = true;
        } else {
            self.category_x.set_target(x);
            self.category_w.set_target(w);
        }
    }

    pub fn trigger_preview_fade(&mut self) {
        if self.reduced_motion {
            self.preview_opacity.snap(1.0);
        } else {
            self.preview_opacity.snap(0.45);
            self.preview_opacity.set_target(1.0);
        }
    }

    /// Clears the QPC baseline after entering idle sleep so wakeup delta stays clean.
    #[inline]
    pub fn pause_clock(&mut self) {
        self.last_qpc_tick = 0;
    }

    /// Returns clamped QPC frame delta in `[0.001, 0.033]` seconds.
    #[inline]
    pub fn next_dt_s(&mut self) -> f32 {
        let now = qpc_now_ticks();
        let dt = if self.last_qpc_tick == 0 {
            1.0 / 120.0
        } else {
            ((now - self.last_qpc_tick) as f64 / self.qpc_freq) as f32
        };
        self.last_qpc_tick = now;
        dt.clamp(MIN_DT_S, MAX_DT_S)
    }

    /// Advances all active springs by `dt_s` seconds (clamped to `[0.001, 0.033]`).
    ///
    /// Returns `true` if any spring is still active and another frame should be scheduled.
    pub fn step(&mut self, dt_s: f32) -> bool {
        let dt = dt_s.clamp(MIN_DT_S, MAX_DT_S);
        let mut active = false;
        active |= self.open_scale.step(dt);
        active |= self.open_y.step(dt);
        active |= self.open_opacity.step(dt);
        active |= self.selection_y.step(dt);
        active |= self.window_height.step(dt);
        active |= self.category_x.step(dt);
        active |= self.category_w.step(dt);
        active |= self.preview_opacity.step(dt);
        active
    }

    /// Convenience helper computing QPC delta automatically and stepping all springs.
    #[inline]
    pub fn step_qpc(&mut self) -> bool {
        let dt = self.next_dt_s();
        self.step(dt)
    }

    pub fn is_animating(&self) -> bool {
        !self.open_scale.is_settled()
            || !self.open_y.is_settled()
            || !self.open_opacity.is_settled()
            || !self.selection_y.is_settled()
            || !self.window_height.is_settled()
            || !self.category_x.is_settled()
            || !self.category_w.is_settled()
            || !self.preview_opacity.is_settled()
    }
}
