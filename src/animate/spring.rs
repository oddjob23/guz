//! Sub-stepped semi-implicit Euler damped harmonic oscillator springs.
//!
//! Sub-stepping at a fixed 240 Hz step ensures identical physical response on
//! 60, 120, 144, and 240 Hz monitors without frame-rate-dependent overshoot.

#![allow(dead_code)]

const SUBSTEP_DT: f32 = 1.0 / 240.0;
const MAX_DT: f32 = 0.033;

/// Critically- or lightly-underdamped spring controlling a single scalar property.
#[derive(Debug, Clone, Copy)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    pub stiffness: f32,
    pub damping: f32,
    pub epsilon: f32,
}

impl Spring {
    #[inline]
    pub const fn new(initial: f32, stiffness: f32, damping: f32, epsilon: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            stiffness,
            damping,
            epsilon,
        }
    }

    /// Subtle scale pop on overlay reveal (`0.962 -> 1.0`).
    #[inline]
    pub const fn open_scale() -> Self {
        Self::new(1.0, 520.0, 34.0, 0.0005)
    }

    /// Crisp vertical settle on overlay reveal (`-10 dp -> 0 dp`).
    #[inline]
    pub const fn open_y() -> Self {
        Self::new(0.0, 500.0, 34.0, 0.15)
    }

    /// Fast fade-in / fade-out opacity (`0.0 -> 1.0`).
    #[inline]
    pub const fn open_opacity() -> Self {
        Self::new(0.0, 480.0, 42.0, 0.002)
    }

    /// Ultra-responsive gliding focus pill inside the result list.
    #[inline]
    pub const fn selection_pill() -> Self {
        Self::new(0.0, 680.0, 44.0, 0.15)
    }

    /// Smooth vertical card height morph between UI modes.
    #[inline]
    pub const fn window_height() -> Self {
        Self::new(116.0, 440.0, 38.0, 0.25)
    }

    /// Sliding category filter pill horizontal position & width.
    #[inline]
    pub const fn category_pill() -> Self {
        Self::new(0.0, 600.0, 42.0, 0.15)
    }

    /// Tactile monitor / inline slider spring (`0.0..=1.0`).
    #[inline]
    pub const fn slider() -> Self {
        Self::new(0.0, 640.0, 42.0, 0.001)
    }

    /// Gentle preview pane cross-fade on selection or mode change.
    #[inline]
    pub const fn preview_fade() -> Self {
        Self::new(1.0, 420.0, 38.0, 0.005)
    }

    /// Immediately jumps to `v` and clears velocity.
    #[inline]
    pub fn snap(&mut self, v: f32) {
        let safe = if v.is_finite() { v } else { 0.0 };
        self.value = safe;
        self.target = safe;
        self.velocity = 0.0;
    }

    /// Updates the spring target without disturbing current velocity.
    #[inline]
    pub fn set_target(&mut self, t: f32) {
        if t.is_finite() {
            self.target = t;
        }
    }

    #[inline]
    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() <= self.epsilon
            && self.velocity.abs() <= self.epsilon * 8.0
    }

    /// Advances the spring by `dt_s` seconds (clamped to `33 ms`).
    ///
    /// Returns `true` while still moving, or `false` once snapped cleanly to target.
    pub fn step(&mut self, dt_s: f32) -> bool {
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }

        let mut remaining = dt_s.clamp(0.0, MAX_DT);
        if !remaining.is_finite() || remaining <= 0.0 {
            return true;
        }

        while remaining > 0.0 {
            let h = remaining.min(SUBSTEP_DT);
            let displacement = self.value - self.target;
            let accel = -self.stiffness * displacement - self.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
            remaining -= h;
        }

        if !self.value.is_finite() || !self.velocity.is_finite() || self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_converges_cleanly() {
        let mut s = Spring::selection_pill();
        s.set_target(156.0);
        let mut active = true;
        for _ in 0..120 {
            active = s.step(1.0 / 120.0);
            if !active {
                break;
            }
        }
        assert!(!active);
        assert_eq!(s.value, 156.0);
        assert_eq!(s.velocity, 0.0);
    }

    #[test]
    fn substepping_matches_across_refresh_rates() {
        let run = |hz: usize| -> f32 {
            let mut s = Spring::open_scale();
            s.snap(0.96);
            s.set_target(1.0);
            let dt = 1.0 / hz as f32;
            let steps = hz / 10; // 100 ms
            for _ in 0..steps {
                s.step(dt);
            }
            s.value
        };

        let v60 = run(60);
        let v120 = run(120);
        let v240 = run(240);
        assert!((v60 - v120).abs() < 0.002);
        assert!((v120 - v240).abs() < 0.002);
    }
}
