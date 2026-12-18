//! Momentum (smooth) scrolling for page surfaces.
//!
//! Units: offsets are CSS pixels, velocity is pixels per second.
//! Motion is exponential friction integrated on each [`tick`], driven
//! by a [`UiClock`] so tests can step time deterministically.

use crate::{ScrollState, UiClock};

/// Velocity clamp in pixels per second.
const MAX_VELOCITY: f32 = 4000.0;

/// Exponential friction rate (1/second) applied per tick.
const FRICTION_RATE: f32 = 8.0;

/// Scroll offset with inertial momentum toward rest.
#[derive(Clone, Debug)]
pub struct SmoothScroller {
    /// Current offset in pixels, always within `0.0..=max_offset`.
    offset: f32,
    /// Current velocity in pixels per second.
    velocity: f32,
    /// Largest legal offset in pixels.
    max_offset: f32,
    /// Last tick timestamp in Unix milliseconds.
    last_now_ms: Option<i64>,
}

/// Sanitizes a maximum offset: finite and positive, else zero.
fn clean_max(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

impl SmoothScroller {
    /// Creates a scroller at rest, clamped to `max_offset` pixels.
    #[must_use]
    pub fn new(max_offset: f32) -> Self {
        Self {
            offset: 0.0,
            velocity: 0.0,
            max_offset: clean_max(max_offset),
            last_now_ms: None,
        }
    }

    /// Current offset in pixels.
    #[must_use]
    pub const fn offset(&self) -> f32 {
        self.offset
    }

    /// Current velocity in pixels per second (positive moves down).
    #[must_use]
    pub const fn velocity(&self) -> f32 {
        self.velocity
    }

    /// Jumps to `offset` without animation, clamped to the legal range.
    pub fn set_offset(&mut self, offset: f32) {
        if !offset.is_finite() {
            return;
        }
        self.offset = offset.clamp(0.0, self.max_offset);
        self.velocity = 0.0;
    }

    /// Largest legal offset in pixels.
    #[must_use]
    pub const fn max_offset(&self) -> f32 {
        self.max_offset
    }

    /// Replaces the maximum offset, clamping the current offset into
    /// range and zeroing velocity when the offset hits a bound.
    pub fn set_max_offset(&mut self, max_offset: f32) {
        self.max_offset = clean_max(max_offset);
        if self.offset < 0.0 {
            self.offset = 0.0;
            self.velocity = 0.0;
        } else if self.offset > self.max_offset {
            self.offset = self.max_offset;
            self.velocity = 0.0;
        }
    }

    /// Adds a wheel impulse of `delta` pixels.
    ///
    /// Each pixel of delta adds 12 px/s of velocity, clamped to
    /// `+-4000` px/s. Non-finite deltas are ignored.
    pub fn scroll_by(&mut self, delta: f32) {
        if !delta.is_finite() {
            return;
        }
        self.velocity = (self.velocity + delta * 12.0).clamp(-MAX_VELOCITY, MAX_VELOCITY);
    }

    /// Aims the scroller at `target` pixels.
    ///
    /// The target is clamped to the legal range and converted into a
    /// velocity of ten times the remaining distance (px/s per px),
    /// clamped to `+-4000` px/s. Friction in [`tick`](Self::tick)
    /// then settles the offset near the target. Non-finite targets
    /// are ignored.
    pub fn scroll_to(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        let clamped = target.clamp(0.0, self.max_offset);
        self.velocity = ((clamped - self.offset) * 10.0).clamp(-MAX_VELOCITY, MAX_VELOCITY);
    }

    /// Advances the physics by the elapsed clock time.
    ///
    /// The first tick only establishes the timestamp (zero delta).
    /// Delta time is clamped to 0.1 s so a stalled frame cannot jump.
    /// Velocity decays exponentially and stops below 0.5 px/s; the
    /// offset is clamped to `0.0..=max_offset` with velocity zeroed
    /// at the bounds.
    pub fn tick(&mut self, clock: &dyn UiClock) {
        let now = clock.now_unix_ms();
        let dt = match self.last_now_ms {
            Some(last) => (now.saturating_sub(last).max(0) as f32) / 1000.0,
            None => 0.0,
        }
        .min(0.1);
        self.last_now_ms = Some(now);
        if dt <= 0.0 {
            return;
        }
        self.velocity *= (-FRICTION_RATE * dt).exp();
        self.offset += self.velocity * dt;
        if self.offset < 0.0 {
            self.offset = 0.0;
            self.velocity = 0.0;
        } else if self.offset > self.max_offset {
            self.offset = self.max_offset;
            self.velocity = 0.0;
        }
        if self.velocity.abs() < 0.5 {
            self.velocity = 0.0;
        }
    }

    /// Returns true when the scroller is at rest.
    #[must_use]
    pub const fn settled(&self) -> bool {
        self.velocity == 0.0
    }

    /// Snapshots this scroller as a [`ScrollState`].
    ///
    /// `viewport_height` is sanitized to zero when non-finite or
    /// negative. Content height is `max_offset + viewport_height`.
    #[must_use]
    pub fn to_scroll_state(&self, viewport_height: f32) -> ScrollState {
        let vh = if viewport_height.is_finite() && viewport_height > 0.0 {
            viewport_height
        } else {
            0.0
        };
        ScrollState::new(self.offset, vh, self.max_offset + vh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{FakeClock, FRAME_165HZ_SECS};

    /// Milliseconds per 165 Hz frame, rounded.
    fn frame_ms() -> i64 {
        (FRAME_165HZ_SECS * 1000.0).round() as i64
    }

    #[test]
    fn impulse_decays_and_moves() {
        let mut scroller = SmoothScroller::new(1000.0);
        scroller.scroll_by(10.0);
        let initial_velocity = scroller.velocity();
        assert!((initial_velocity - 120.0).abs() < 0.001);

        // First tick establishes the timestamp (zero delta, no motion).
        scroller.tick(&FakeClock::new(0));
        assert_eq!(scroller.offset(), 0.0);

        scroller.tick(&FakeClock::new(16));
        assert!(scroller.offset() > 0.0);
        assert!(scroller.velocity() < initial_velocity);
        assert!(scroller.velocity() > 0.0);
    }

    #[test]
    fn offset_clamps_at_max() {
        let mut scroller = SmoothScroller::new(100.0);
        scroller.scroll_by(100_000.0);
        scroller.tick(&FakeClock::new(0));
        let mut now: i64 = 0;
        for _ in 0..10 {
            now += 16;
            scroller.tick(&FakeClock::new(now));
            assert!(scroller.offset() <= scroller.max_offset());
        }
        assert_eq!(scroller.offset(), 100.0);
    }

    #[test]
    fn non_finite_delta_is_ignored() {
        let mut scroller = SmoothScroller::new(1000.0);
        scroller.scroll_by(f32::NAN);
        scroller.scroll_by(f32::INFINITY);
        scroller.scroll_to(f32::NAN);
        scroller.tick(&FakeClock::new(0));
        scroller.tick(&FakeClock::new(16));
        assert_eq!(scroller.offset(), 0.0);
        assert_eq!(scroller.velocity(), 0.0);
        assert!(scroller.settled());
    }

    #[test]
    fn settles_after_repeated_ticks() {
        let mut scroller = SmoothScroller::new(1000.0);
        scroller.scroll_by(10.0);
        let step = frame_ms().max(1);
        let mut now: i64 = 0;
        scroller.tick(&FakeClock::new(now));
        for _ in 0..200 {
            now += step;
            scroller.tick(&FakeClock::new(now));
        }
        assert!(scroller.settled());
        assert!(scroller.offset() > 0.0);
        assert!(scroller.offset() < scroller.max_offset());
    }

    #[test]
    fn max_offset_sanitizes_and_clamps() {
        let scroller = SmoothScroller::new(f32::NAN);
        assert_eq!(scroller.max_offset(), 0.0);

        let mut scroller = SmoothScroller::new(50.0);
        scroller.scroll_to(50.0);
        scroller.tick(&FakeClock::new(0));
        for now in [16, 32, 48, 64, 80, 96, 112, 128] {
            scroller.tick(&FakeClock::new(now));
        }
        scroller.set_max_offset(10.0);
        assert!(scroller.offset() <= 10.0);

        let state = scroller.to_scroll_state(600.0);
        assert!((state.content_height - 610.0).abs() < 0.001);
        assert!((state.viewport_height - 600.0).abs() < 0.001);
    }
}
