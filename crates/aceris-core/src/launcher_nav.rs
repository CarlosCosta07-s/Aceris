//! Launcher navigation shared by every frontend.
//!
//! Desktop (GilRs) and Android (key events and motion axes) both reduce their
//! physical input to the same bit mask, run it through the same auto-repeat
//! and hand it to [`Library::apply_navigation`], so a controller behaves
//! identically on both platforms: same thresholds, same repeat timing and the
//! same meaning for each button.

use std::time::{Duration, Instant};

pub const NAV_UP: u8 = 1 << 0;
pub const NAV_DOWN: u8 = 1 << 1;
pub const NAV_LEFT: u8 = 1 << 2;
pub const NAV_RIGHT: u8 = 1 << 3;
pub const NAV_CONFIRM: u8 = 1 << 4;
pub const NAV_CANCEL: u8 = 1 << 5;
/// Shoulder buttons: previous / next section (Settings tab, collection tab).
pub const NAV_SECTION_PREV: u8 = 1 << 6;
pub const NAV_SECTION_NEXT: u8 = 1 << 7;
pub const NAV_DIRECTIONS: u8 = NAV_UP | NAV_DOWN | NAV_LEFT | NAV_RIGHT;

/// Stick deflection needed before it counts as a direction press.
pub const STICK_THRESHOLD: f32 = 0.60;
/// Delay before a held direction starts repeating, then the repeat interval.
pub const REPEAT_DELAY: Duration = Duration::from_millis(420);
pub const REPEAT_INTERVAL: Duration = Duration::from_millis(110);

/// Result of applying navigation to the launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationOutcome {
    /// Selection or page changed (or nothing needed to happen).
    Handled,
    /// The selected game should start now.
    Launch,
}

/// Maps a stick position to one launcher direction. `vertical` is positive up.
pub fn stick_navigation_mask(horizontal: f32, vertical: f32) -> u8 {
    let clean = |value: f32| {
        if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    };
    let (horizontal, vertical) = (clean(horizontal), clean(vertical));
    let (h, v) = (horizontal.abs(), vertical.abs());
    if h < STICK_THRESHOLD && v < STICK_THRESHOLD {
        return 0;
    }
    if h > v {
        if horizontal < 0.0 {
            NAV_LEFT
        } else {
            NAV_RIGHT
        }
    } else if vertical > 0.0 {
        NAV_UP
    } else {
        NAV_DOWN
    }
}

/// Edge detection plus auto-repeat for held directions. Confirm and cancel
/// stay edge-triggered. `now` is any monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct DirectionRepeat {
    next_repeat: Option<Duration>,
}

impl DirectionRepeat {
    pub fn update(&mut self, current: u8, previous: u8, now: Duration) -> u8 {
        let held = current & NAV_DIRECTIONS;
        let mut result = current & !previous;
        if held == 0 {
            self.next_repeat = None;
        } else if held != previous & NAV_DIRECTIONS || self.next_repeat.is_none() {
            self.next_repeat = Some(now + REPEAT_DELAY);
        } else if self.next_repeat.is_some_and(|due| now >= due) {
            result |= held;
            self.next_repeat = Some(now + REPEAT_INTERVAL);
        }
        result
    }
}

/// Self-contained navigator for frontends that receive press and release
/// events separately (Android): it remembers the held mask and its own clock.
#[derive(Clone, Copy, Debug)]
pub struct LauncherNavigator {
    repeat: DirectionRepeat,
    previous: u8,
    clock: Instant,
}

impl Default for LauncherNavigator {
    fn default() -> Self {
        Self {
            repeat: DirectionRepeat::default(),
            previous: 0,
            clock: Instant::now(),
        }
    }
}

impl LauncherNavigator {
    /// Feeds the currently held mask and returns the actions due this tick:
    /// new presses plus repeats of held directions.
    pub fn update(&mut self, held: u8) -> u8 {
        let due = self
            .repeat
            .update(held, self.previous, self.clock.elapsed());
        self.previous = held;
        due
    }

    pub fn reset(&mut self) {
        self.repeat = DirectionRepeat::default();
        self.previous = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_uses_threshold_and_dominant_axis() {
        assert_eq!(stick_navigation_mask(0.59, 0.0), 0);
        assert_eq!(stick_navigation_mask(-0.60, 0.0), NAV_LEFT);
        assert_eq!(stick_navigation_mask(0.0, 0.61), NAV_UP);
        assert_eq!(stick_navigation_mask(0.0, -0.61), NAV_DOWN);
        assert_eq!(stick_navigation_mask(0.8, 0.7), NAV_RIGHT);
        assert_eq!(stick_navigation_mask(0.7, 0.8), NAV_UP);
        assert_eq!(stick_navigation_mask(f32::NAN, 0.0), 0);
    }

    #[test]
    fn directions_repeat_after_a_delay_but_confirm_does_not() {
        let mut repeat = DirectionRepeat::default();
        let start = Duration::from_secs(1);
        assert_eq!(repeat.update(NAV_DOWN, 0, start), NAV_DOWN);
        assert_eq!(
            repeat.update(NAV_DOWN, NAV_DOWN, start + Duration::from_millis(300)),
            0
        );
        assert_eq!(
            repeat.update(
                NAV_DOWN,
                NAV_DOWN,
                start + REPEAT_DELAY + Duration::from_millis(1)
            ),
            NAV_DOWN
        );
        assert_eq!(
            repeat.update(
                NAV_DOWN,
                NAV_DOWN,
                start + REPEAT_DELAY + Duration::from_millis(20)
            ),
            0
        );
        let mut repeat = DirectionRepeat::default();
        assert_eq!(repeat.update(NAV_CONFIRM, 0, start), NAV_CONFIRM);
        assert_eq!(
            repeat.update(NAV_CONFIRM, NAV_CONFIRM, start + Duration::from_secs(5)),
            0
        );
    }

    #[test]
    fn navigator_tracks_press_and_release() {
        let mut navigator = LauncherNavigator::default();
        assert_eq!(navigator.update(NAV_RIGHT), NAV_RIGHT);
        assert_eq!(navigator.update(NAV_RIGHT), 0);
        assert_eq!(navigator.update(0), 0);
        assert_eq!(navigator.update(NAV_RIGHT), NAV_RIGHT);
    }
}
