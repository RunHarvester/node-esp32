//! Buttons and dimming: a debounced two-button gesture machine, the 5-minute dimmer and the
//! controller that joins them with the screen page. All times are milliseconds from any start; the board feeds the raw
//! GPIO levels, QEMU injects whole gestures from serial commands.

use rh_fw_logic::model::{Snapshot, Status};

use crate::view::{scene_for, DeviceInfo, Page, Pairing, Scene};

/// A level must hold this long to count (contact bounce).
pub const DEBOUNCE_MS: u64 = 30;
/// A press this long on the right button (GPIO14) is the long press.
pub const LONG_MS: u64 = 800;
/// Both buttons held this long: factory reset.
pub const RESET_MS: u64 = 10_000;
/// Without a press for this long the screen dims.
pub const DIM_AFTER_MS: u64 = 5 * 60 * 1000;
/// Backlight while dimmed, percent of full.
pub const DIM_PERCENT: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// Either button, released before [`LONG_MS`].
    Short,
    /// The right button held for [`LONG_MS`], reported while still held.
    Long,
    /// Both buttons held for [`RESET_MS`], reported once.
    BothHeld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Pause, or resume when paused.
    TogglePause,
    /// The hook for the factory reset, which erases the settings.
    FactoryReset,
}

#[derive(Default)]
struct Debounced {
    stable: bool,
    candidate: bool,
    since: u64,
}

impl Debounced {
    fn update(&mut self, now: u64, raw: bool) -> bool {
        if raw != self.candidate {
            self.candidate = raw;
            self.since = now;
        }

        if self.candidate != self.stable && now.saturating_sub(self.since) >= DEBOUNCE_MS {
            self.stable = self.candidate;
        }

        self.stable
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// One button held: `right` tells which, `long` that the long press already fired.
    Single {
        right: bool,
        since: u64,
        long: bool,
    },
    Both {
        since: u64,
        fired: bool,
    },
    /// A gesture that ended in a way that means nothing: wait until everything is released.
    Draining,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Events {
    /// A press just started from rest (what wakes a dimmed screen).
    pub pressed: bool,
    pub gesture: Option<Gesture>,
}

pub struct Buttons {
    left: Debounced,
    right: Debounced,
    state: State,
}

impl Default for Buttons {
    fn default() -> Self {
        Self {
            left: Debounced::default(),
            right: Debounced::default(),
            state: State::Idle,
        }
    }
}

impl Buttons {
    pub fn is_idle(&self) -> bool {
        self.state == State::Idle
    }

    /// `left` is GPIO0, `right` is GPIO14; `true` is pressed. Call every few milliseconds.
    pub fn update(&mut self, now: u64, left: bool, right: bool) -> Events {
        let (left, right) = (self.left.update(now, left), self.right.update(now, right));
        let mut events = Events::default();

        self.state = match self.state {
            State::Idle => match (left, right) {
                (false, false) => State::Idle,
                (true, true) => {
                    events.pressed = true;
                    State::Both {
                        since: now,
                        fired: false,
                    }
                }
                (only_left, _) => {
                    events.pressed = true;
                    State::Single {
                        right: !only_left,
                        since: now,
                        long: false,
                    }
                }
            },
            State::Single {
                right: is_right,
                since,
                long,
            } => {
                let (own, other) = if is_right { (right, left) } else { (left, right) };

                match (own, other) {
                    (true, true) => State::Both {
                        since: now,
                        fired: false,
                    },
                    (false, true) => State::Draining,
                    (false, false) => {
                        if !long && now - since < LONG_MS {
                            events.gesture = Some(Gesture::Short);
                        }

                        State::Idle
                    }
                    (true, false) if is_right && !long && now - since >= LONG_MS => {
                        events.gesture = Some(Gesture::Long);
                        State::Single {
                            right: true,
                            since,
                            long: true,
                        }
                    }
                    (true, false) => self.state,
                }
            }
            State::Both { since, fired } => match (left, right) {
                (true, true) if !fired && now - since >= RESET_MS => {
                    events.gesture = Some(Gesture::BothHeld);
                    State::Both { since, fired: true }
                }
                (true, true) => self.state,
                (false, false) => State::Idle,
                _ => State::Draining,
            },
            State::Draining => {
                if left || right {
                    State::Draining
                } else {
                    State::Idle
                }
            }
        };

        events
    }
}

pub struct Dimmer {
    last_activity: u64,
    dimmed: bool,
    timeout: u64,
}

impl Dimmer {
    pub fn new(now: u64) -> Self {
        Self {
            last_activity: now,
            dimmed: false,
            timeout: DIM_AFTER_MS,
        }
    }

    /// Dev override of the timeout (QEMU tests do not wait five minutes).
    pub fn set_timeout(&mut self, timeout_ms: u64) {
        self.timeout = timeout_ms;
    }

    /// Dims when the quiet time is over.
    pub fn tick(&mut self, now: u64) {
        if now.saturating_sub(self.last_activity) >= self.timeout {
            self.dimmed = true;
        }
    }

    /// Records activity and wakes the screen; says whether it was dimmed.
    pub fn touch(&mut self, now: u64) -> bool {
        self.last_activity = now;

        std::mem::replace(&mut self.dimmed, false)
    }

    pub fn dimmed(&self) -> bool {
        self.dimmed
    }

    /// Backlight in percent.
    pub fn percent(&self) -> u32 {
        if self.dimmed {
            DIM_PERCENT
        } else {
            100
        }
    }
}

pub struct Controller {
    page: Page,
    buttons: Buttons,
    dimmer: Dimmer,
    /// The press that woke the screen: its gesture does nothing.
    swallow: bool,
    revoked_since: Option<u64>,
}

impl Controller {
    pub fn new(now: u64) -> Self {
        Self {
            page: Page::Home,
            buttons: Buttons::default(),
            dimmer: Dimmer::new(now),
            swallow: false,
            revoked_since: None,
        }
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn dimmed(&self) -> bool {
        self.dimmer.dimmed()
    }

    pub fn backlight_percent(&self) -> u32 {
        self.dimmer.percent()
    }

    pub fn set_dim_timeout(&mut self, timeout_ms: u64) {
        self.dimmer.set_timeout(timeout_ms);
    }

    /// Board: the raw levels of GPIO0 and GPIO14.
    pub fn poll(&mut self, now: u64, left: bool, right: bool) -> Option<Action> {
        self.dimmer.tick(now);

        let events = self.buttons.update(now, left, right);

        if events.pressed && self.dimmer.touch(now) {
            self.swallow = true;
        }

        let action = events.gesture.and_then(|gesture| self.apply(now, gesture));

        if self.buttons.is_idle() {
            self.swallow = false;
        }

        action
    }

    /// QEMU: a whole gesture from a serial command, as if the buttons had done it just now.
    pub fn inject(&mut self, now: u64, gesture: Gesture) -> Option<Action> {
        self.dimmer.tick(now);
        self.swallow = self.dimmer.touch(now);

        let action = self.apply(now, gesture);

        self.swallow = false;
        action
    }

    fn apply(&mut self, now: u64, gesture: Gesture) -> Option<Action> {
        // Ten seconds of both buttons is no accident and the screen has been awake for all of them.
        if gesture == Gesture::BothHeld {
            self.dimmer.touch(now);
            return Some(Action::FactoryReset);
        }

        if self.swallow {
            return None;
        }

        self.dimmer.touch(now);

        match gesture {
            Gesture::Short => {
                self.page = match self.page {
                    Page::Home => Page::Service,
                    Page::Service => Page::Home,
                };

                None
            }
            _ => Some(Action::TogglePause),
        }
    }

    /// The scene to draw now; tracks how long the status has been "revoked".
    pub fn scene(&mut self, now: u64, snapshot: Snapshot, device: DeviceInfo, pairing: Option<Pairing>) -> Scene {
        if snapshot.status == Status::Revoked {
            self.revoked_since.get_or_insert(now);
        } else {
            self.revoked_since = None;
        }

        let revoked_for = self.revoked_since.map_or(0, |since| (now - since) / 1000);

        scene_for(self.page, snapshot, device, revoked_for, pairing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Holds the levels from `from` to `to` ms (10 ms polls) and collects what the controller does.
    fn hold(controller: &mut Controller, from: u64, to: u64, left: bool, right: bool) -> Vec<Action> {
        (from..=to)
            .step_by(10)
            .filter_map(|now| controller.poll(now, left, right))
            .collect()
    }

    #[test]
    fn short_long_and_both_buttons() {
        let mut controller = Controller::new(0);

        // Short press of either button switches the screen on release; a bounce before it is ignored.
        controller.poll(0, false, true);
        controller.poll(5, false, false);
        hold(&mut controller, 10, 300, false, true);
        assert_eq!(controller.page(), Page::Home, "not released yet");
        hold(&mut controller, 310, 400, false, false);
        assert_eq!(controller.page(), Page::Service);

        // GPIO0 short: back.
        hold(&mut controller, 1000, 1200, true, false);
        hold(&mut controller, 1210, 1300, false, false);
        assert_eq!(controller.page(), Page::Home);

        // Right long press: pause once, while held, and no screen change on release.
        let during = hold(&mut controller, 2000, 3000, false, true);
        let after = hold(&mut controller, 3010, 3100, false, false);
        assert_eq!(during, vec![Action::TogglePause]);
        assert!(after.is_empty());
        assert_eq!(controller.page(), Page::Home);

        // Left long press does nothing at all.
        hold(&mut controller, 4000, 5000, true, false);
        hold(&mut controller, 5010, 5100, false, false);
        assert_eq!(controller.page(), Page::Home);

        // Both for 10 s: factory reset once, nothing on release; 9 s is not enough.
        assert!(hold(&mut controller, 6000, 15_000, true, true).is_empty());
        hold(&mut controller, 15_010, 15_100, false, false);
        let reset = hold(&mut controller, 20_000, 31_000, true, true);
        assert_eq!(reset, vec![Action::FactoryReset]);
        hold(&mut controller, 31_010, 31_100, false, false);
        assert_eq!(controller.page(), Page::Home);
    }

    #[test]
    fn the_first_press_on_a_dim_screen_only_wakes_it() {
        let mut controller = Controller::new(0);
        let dim_at = DIM_AFTER_MS;

        hold(&mut controller, dim_at - 10, dim_at, false, false);
        assert!(controller.dimmed());
        assert_eq!(controller.backlight_percent(), DIM_PERCENT);

        // A short press wakes it; the page stays.
        hold(&mut controller, dim_at + 100, dim_at + 300, false, true);
        assert!(!controller.dimmed(), "awake from the first moment of the press");
        hold(&mut controller, dim_at + 310, dim_at + 400, false, false);
        assert_eq!(controller.page(), Page::Home);

        // The next press works.
        hold(&mut controller, dim_at + 1000, dim_at + 1200, false, true);
        hold(&mut controller, dim_at + 1210, dim_at + 1300, false, false);
        assert_eq!(controller.page(), Page::Service);

        // A long press that wakes the screen does not pause either; another one does.
        let later = dim_at + 1300 + DIM_AFTER_MS;

        hold(&mut controller, later - 10, later, false, false);
        assert!(controller.dimmed());
        assert!(hold(&mut controller, later + 100, later + 1500, false, true).is_empty());
        hold(&mut controller, later + 1510, later + 1600, false, false);
        assert_eq!(
            hold(&mut controller, later + 2000, later + 3000, false, true),
            vec![Action::TogglePause]
        );

        // Serial gestures follow the same rule.
        controller.dimmer.touch(later + 3100);
        controller.dimmer.tick(later + 3100 + DIM_AFTER_MS);
        assert_eq!(controller.inject(later + 3100 + DIM_AFTER_MS, Gesture::Long), None);
        assert_eq!(
            controller.inject(later + 3200 + DIM_AFTER_MS, Gesture::Long),
            Some(Action::TogglePause)
        );

        // Activity restarts the five minutes.
        controller.dimmer.tick(later + 3200 + DIM_AFTER_MS + DIM_AFTER_MS - 1);
        assert!(!controller.dimmed());
    }

    #[test]
    fn access_revoked_shows_ten_seconds_then_the_pairing_screen() {
        use crate::demo::{device, snapshot};

        let mut controller = Controller::new(0);
        let mut scene = |now: u64, status: Status| controller.scene(now, snapshot(status), device(), None).name();

        assert_eq!(scene(1_000, Status::Online), "main");
        assert_eq!(scene(2_000, Status::Revoked), "revoked");
        assert_eq!(scene(11_900, Status::Revoked), "revoked");
        assert_eq!(scene(12_000, Status::Revoked), "pairing");
        // A new pairing brings the node back; a later revocation starts the ten seconds again.
        assert_eq!(scene(13_000, Status::Online), "main");
        assert_eq!(scene(14_000, Status::Revoked), "revoked");
    }
}
