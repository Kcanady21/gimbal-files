// SPDX-License-Identifier: GPL-3.0-or-later
//! Ctrl+scroll zoom: wheel notches and touchpad deltas to zoom commands.
//!
//! `GtkEventControllerScroll` reports a wheel notch as one unit and a
//! touchpad's smooth gesture in surface units, ten to a notch, negative
//! upward (gtk-4.22.4:gtk/gtkeventcontrollerscroll.c:68,390-460). [`notches`]
//! brings both to notches; one accumulator turns them into `view.zoom-in` or
//! `view.zoom-out`, rate-limited so a fast spin cannot queue config writes
//! faster than the scale can change.

use fm_core::config::{MAX_SCALE, MIN_SCALE};

/// One wheel notch: a delta whose magnitude reaches this is one step.
pub const STEP: f64 = 1.0;

/// GTK's own surface-to-notch mapping
/// (gtk-4.22.4:gtk/gtkeventcontrollerscroll.c:68): a touchpad reports its
/// deltas in surface units, and this many make one wheel notch.
pub const SURFACE_UNITS_PER_NOTCH: f64 = 10.0;

/// At most one step per this many milliseconds; the rest of a burst is
/// dropped instead of replayed later.
pub const STEP_INTERVAL_MS: u64 = 30;

/// A wheel sends no `scroll-end`, so a quiet gap also ends its gesture. This
/// keeps the at-the-limit log line to one per gesture.
pub const GESTURE_GAP_MS: u64 = 300;

/// The direction a scroll step moves the scale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Zoom {
    In,
    Out,
}

impl Zoom {
    /// The registry command the step dispatches.
    pub fn command(self) -> &'static str {
        match self {
            Zoom::In => "view.zoom-in",
            Zoom::Out => "view.zoom-out",
        }
    }
}

/// Scroll up is GTK's negative `dy`, scroll down its positive `dy`. A zero
/// delta never steps.
pub fn direction(dy: f64) -> Option<Zoom> {
    if dy < 0.0 {
        Some(Zoom::In)
    } else if dy > 0.0 {
        Some(Zoom::Out)
    } else {
        None
    }
}

/// Normalise a delta to wheel notches. A wheel reports notches; a touchpad
/// reports surface units, ten to a notch.
pub fn notches(dy: f64, surface: bool) -> f64 {
    if surface {
        dy / SURFACE_UNITS_PER_NOTCH
    } else {
        dy
    }
}

/// Whether the config's scale already sits at the end this step would move
/// past. `view.zoom-*` returns `None` there, so dispatching would fail; the
/// controller checks first and stays quiet.
pub fn at_limit(zoom: Zoom, scale: f64) -> bool {
    match zoom {
        Zoom::In => scale >= MAX_SCALE,
        Zoom::Out => scale <= MIN_SCALE,
    }
}

/// Turns vertical scroll deltas into at most one zoom step each.
#[derive(Debug, Default)]
pub struct Accumulator {
    remainder: f64,
    last_event_ms: Option<u64>,
    last_step_ms: Option<u64>,
    limit_logged: bool,
}

impl Accumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one vertical delta in wheel notches. `now_ms` is a monotonic clock in
    /// milliseconds. A wheel's whole notch returns a step at once; a touchpad's
    /// fractions add up until they pass [`STEP`], keeping the rest.
    pub fn push(&mut self, dy: f64, now_ms: u64) -> Option<Zoom> {
        // A wheel has no scroll-begin or scroll-end, so a quiet gap starts a
        // new gesture and clears both the remainder and the one-line flag.
        if self
            .last_event_ms
            .is_some_and(|last| now_ms.saturating_sub(last) >= GESTURE_GAP_MS)
        {
            self.remainder = 0.0;
            self.limit_logged = false;
        }
        self.last_event_ms = Some(now_ms);
        if dy == 0.0 {
            return None;
        }
        if self.remainder != 0.0 && self.remainder.signum() != dy.signum() {
            self.remainder = 0.0;
        }
        self.remainder += dy;
        if self.remainder.abs() < STEP {
            return None;
        }

        let zoom = direction(self.remainder)?;
        self.remainder -= self.remainder.signum() * STEP;
        if self.remainder.abs() >= STEP {
            // A fast wheel or a kinetic fling: drop the excess rather than
            // replaying a queue of steps afterwards.
            self.remainder = 0.0;
        }
        match self.last_step_ms {
            Some(last) if now_ms.saturating_sub(last) < STEP_INTERVAL_MS => None,
            _ => {
                self.last_step_ms = Some(now_ms);
                Some(zoom)
            }
        }
    }

    /// The controller's `scroll-end`: the next gesture starts clean.
    pub fn finish(&mut self) {
        self.remainder = 0.0;
        self.last_event_ms = None;
        self.last_step_ms = None;
        self.limit_logged = false;
    }

    /// True once per gesture, for the single at-the-limit log line.
    pub fn note_limit(&mut self) -> bool {
        if self.limit_logged {
            false
        } else {
            self.limit_logged = true;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wheel_notch_is_one_step_and_zero_is_none() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(1.0, 0), Some(Zoom::Out));
        assert_eq!(accumulator.push(0.0, 100), None);
        assert_eq!(accumulator.push(-1.0, 200), Some(Zoom::In));
    }

    #[test]
    fn touchpad_fractions_add_up_and_keep_the_remainder() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(0.30, 0), None);
        assert_eq!(accumulator.push(0.30, 20), None);
        assert_eq!(accumulator.push(0.30, 40), None);
        assert_eq!(accumulator.push(0.30, 60), Some(Zoom::Out));
        // 1.20 crossed the threshold; 0.20 stays for the next step.
        assert_eq!(accumulator.push(0.30, 80), None);
        assert_eq!(accumulator.push(0.30, 100), None);
        assert_eq!(accumulator.push(0.30, 120), Some(Zoom::Out));
    }

    #[test]
    fn a_direction_reversal_drops_the_old_remainder() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(0.6, 0), None);
        // Reset to zero before adding -0.5; without the reset the two would
        // cancel to 0.1 and the next push would not step.
        assert_eq!(accumulator.push(-0.5, 10), None);
        assert_eq!(accumulator.push(-0.6, 20), Some(Zoom::In));
    }

    #[test]
    fn a_burst_emits_at_most_one_step_per_interval() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(1.0, 0), Some(Zoom::Out));
        assert_eq!(accumulator.push(1.0, 10), None);
        assert_eq!(accumulator.push(1.0, 20), None);
        assert_eq!(accumulator.push(1.0, 30), Some(Zoom::Out));
    }

    #[test]
    fn a_large_delta_drops_its_excess_instead_of_replaying_it() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(-8.0, 0), Some(Zoom::In));
        // -7.0 was dropped, so one quiet notch does not step again.
        assert_eq!(accumulator.push(-0.5, 100), None);
    }

    #[test]
    fn the_limit_line_is_written_once_per_gesture() {
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(1.0, 0), Some(Zoom::Out));
        assert!(accumulator.note_limit());
        assert!(!accumulator.note_limit());

        // scroll-end starts a new gesture.
        accumulator.finish();
        assert!(accumulator.note_limit());

        // So does a wheel's quiet gap.
        let mut accumulator = Accumulator::new();
        assert_eq!(accumulator.push(1.0, 0), Some(Zoom::Out));
        assert!(accumulator.note_limit());
        assert_eq!(accumulator.push(1.0, GESTURE_GAP_MS), Some(Zoom::Out));
        assert!(accumulator.note_limit());
    }

    #[test]
    fn touchpad_surface_units_are_ten_to_a_notch() {
        assert_eq!(notches(10.0, true), STEP);
        assert_eq!(notches(25.0, true), 2.5);
        assert_eq!(notches(-10.0, true), -STEP);
        assert_eq!(notches(1.0, false), STEP);
        assert_eq!(notches(-3.0, false), -3.0);
    }

    #[test]
    fn the_direction_maps_up_to_zoom_in_and_down_to_zoom_out() {
        assert_eq!(direction(-0.2), Some(Zoom::In));
        assert_eq!(direction(-1.0), Some(Zoom::In));
        assert_eq!(direction(0.2), Some(Zoom::Out));
        assert_eq!(direction(1.0), Some(Zoom::Out));
        assert_eq!(direction(0.0), None);
        assert_eq!(Zoom::In.command(), "view.zoom-in");
        assert_eq!(Zoom::Out.command(), "view.zoom-out");
    }

    #[test]
    fn the_scale_limits_stop_the_matching_direction() {
        assert!(at_limit(Zoom::In, MAX_SCALE));
        assert!(at_limit(Zoom::Out, MIN_SCALE));
        assert!(!at_limit(Zoom::In, MAX_SCALE - 0.05));
        assert!(!at_limit(Zoom::Out, MIN_SCALE + 0.05));
    }
}
