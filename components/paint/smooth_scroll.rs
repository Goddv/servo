/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Smooth scrolling for input that arrives in coarse steps, such as the notches of a mouse
//! wheel. Instead of jumping by a whole step at once, the page glides to its new position over
//! a few frames, as it does in other browsers. Input that already arrives as a smooth stream of
//! small deltas, such as a touchpad's, does not need this.

use std::cell::Cell;
use std::time::{Duration, Instant};

use embedder_traits::PaintHitTestResult;
use servo_base::id::WebViewId;
use webrender_api::units::{DevicePoint, DeviceVector2D};

use crate::painter::Painter;
use crate::refresh_driver::RefreshDriverObserver;
use crate::webview_renderer::WebViewRenderer;

/// How quickly an animation closes the distance that remains: after this long, about 63% of
/// it has been covered, and almost all of it after four times as long. This gives the
/// fast start and gentle stop of other browsers, which take about 150 ms to settle.
const TIME_CONSTANT: Duration = Duration::from_millis(36);

/// The frame time to assume for the first frame of an animation, before there is a previous
/// frame to measure from.
const FIRST_FRAME: Duration = Duration::from_micros(16_667);

/// Once less than this many device pixels remain, the animation applies the rest at once.
const SETTLE_DISTANCE: f32 = 0.5;

#[derive(Default)]
pub(crate) struct SmoothScroll {
    /// The part of the requested scroll that has not been applied yet.
    remaining: DeviceVector2D,
    /// Where the scroll was requested. The first step scrolls the node under this point.
    point: DevicePoint,
    /// When the previous step was taken, if the animation has taken one.
    last_step: Option<Instant>,
    /// The node that this animation scrolls, once the first step has found it. Later steps
    /// keep scrolling it, even when another scroll container moves under the pointer.
    latched: Option<PaintHitTestResult>,
    /// Whether the refresh driver is giving this animation frames.
    pub(crate) observing_frames: Cell<bool>,
}

impl SmoothScroll {
    /// Add `delta` to the distance left to scroll, at `point`.
    pub(crate) fn add(&mut self, delta: DeviceVector2D, point: DevicePoint) {
        if !self.is_animating() {
            self.latched = None;
            self.last_step = None;
        }
        // Scrolling back the other way starts over from where the page is now.
        if self.remaining.dot(delta) < 0.0 {
            self.remaining = DeviceVector2D::zero();
        }
        self.remaining += delta;
        self.point = point;
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.remaining != DeviceVector2D::zero()
    }

    /// Take the next step of the animation for a frame that starts at `now`, returning the
    /// delta to scroll by and where, or `None` once the animation has finished.
    pub(crate) fn step(&mut self, now: Instant) -> Option<(DeviceVector2D, DevicePoint)> {
        if !self.is_animating() {
            return None;
        }
        let elapsed = self.last_step.map_or(FIRST_FRAME, |last_step| {
            now.saturating_duration_since(last_step)
        });
        self.last_step = Some(now);

        let fraction = 1.0 - (-elapsed.as_secs_f32() / TIME_CONSTANT.as_secs_f32()).exp();
        let mut delta = self.remaining * fraction;
        if (self.remaining - delta).length() < SETTLE_DISTANCE {
            delta = self.remaining;
        }
        self.remaining -= delta;
        Some((delta, self.point))
    }

    /// The node that this animation scrolls, if a step has scrolled one.
    pub(crate) fn latched(&self) -> Option<&PaintHitTestResult> {
        self.latched.as_ref()
    }

    /// Record the node that a step of this animation scrolled.
    pub(crate) fn latch(&mut self, hit_test_result: PaintHitTestResult) {
        self.latched = Some(hit_test_result);
    }

    /// Stop the animation, for instance because the node it scrolls cannot scroll any further.
    pub(crate) fn stop(&mut self) {
        self.remaining = DeviceVector2D::zero();
        self.latched = None;
        self.last_step = None;
    }
}

/// Gives a [`SmoothScroll`] a step at the start of every frame while it animates.
pub(crate) struct SmoothScrollRefreshDriverObserver {
    pub webview_id: WebViewId,
}

impl RefreshDriverObserver for SmoothScrollRefreshDriverObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        painter
            .webview_renderer_mut(self.webview_id)
            .is_some_and(WebViewRenderer::update_smooth_scroll_at_new_frame_start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(scroll: &mut SmoothScroll, start: Instant, frames: u32) -> DeviceVector2D {
        let mut total = DeviceVector2D::zero();
        for frame in 1..=frames {
            let Some((delta, _)) = scroll.step(start + FIRST_FRAME * frame) else {
                break;
            };
            total += delta;
        }
        total
    }

    #[test]
    fn steps_add_up_to_the_whole_scroll_and_then_stop() {
        let mut scroll = SmoothScroll::default();
        scroll.add(
            DeviceVector2D::new(0.0, 114.0),
            DevicePoint::new(10.0, 10.0),
        );
        let start = Instant::now();
        let first = scroll.step(start).unwrap().0;
        assert!(
            first.y > 0.0 && first.y < 114.0,
            "the first frame moves part of the way"
        );
        let rest = run(&mut scroll, start, 60);
        assert_eq!(first + rest, DeviceVector2D::new(0.0, 114.0));
        assert!(!scroll.is_animating());
        assert!(scroll.step(start + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn settles_within_a_quarter_of_a_second_at_60_hz() {
        let mut scroll = SmoothScroll::default();
        scroll.add(DeviceVector2D::new(0.0, 400.0), DevicePoint::zero());
        run(&mut scroll, Instant::now(), 15);
        assert!(!scroll.is_animating());
    }

    #[test]
    fn notches_in_the_same_direction_accumulate() {
        let mut scroll = SmoothScroll::default();
        let start = Instant::now();
        scroll.add(DeviceVector2D::new(0.0, 100.0), DevicePoint::zero());
        let mut total = scroll.step(start).unwrap().0;
        scroll.add(DeviceVector2D::new(0.0, 100.0), DevicePoint::zero());
        total += run(&mut scroll, start, 60);
        assert_eq!(total, DeviceVector2D::new(0.0, 200.0));
    }

    #[test]
    fn reversing_drops_what_was_left_the_other_way() {
        let mut scroll = SmoothScroll::default();
        let start = Instant::now();
        scroll.add(DeviceVector2D::new(0.0, 100.0), DevicePoint::zero());
        let moved = scroll.step(start).unwrap().0;
        scroll.add(DeviceVector2D::new(0.0, -50.0), DevicePoint::zero());
        let rest = run(&mut scroll, start, 60);
        assert_eq!(rest, DeviceVector2D::new(0.0, -50.0));
        assert!(moved.y > 0.0);
    }
}
