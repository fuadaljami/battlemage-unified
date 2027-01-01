//! The title scales its own effects. At zero it can still submit nonzero
//! GameInput levels, trigger effects and PadHaptics audio. Mute all three,
//! without applying a second gain curve at any other slider position.
use std::sync::atomic::{AtomicU32, Ordering};

use super::{haptics, playstation};

// Even generations are audible. Invalidate requests on each edge so even
// a mute/unmute between worker ticks cannot replay a held effect.
static GENERATION: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Feedback(u32);

impl Feedback {
    pub(super) const INITIAL: Self = Self(0);

    pub(super) fn current() -> Self {
        Self(GENERATION.load(Ordering::Acquire))
    }

    pub(super) fn enabled(self) -> bool {
        self.0 & 1 == 0
    }

    pub(super) fn with_strength(self, strength: u32) -> Self {
        if strength <= 10 && (strength != 0) != self.enabled() {
            Self(self.0.wrapping_add(1))
        } else {
            self
        }
    }

    pub(super) fn motors(self, low: u16, high: u16) -> Motors {
        if !self.enabled() {
            return Motors::default();
        }
        // Even generation leaves bit 32 available as a pending flag.
        Motors((u64::from(self.0 | 1) << 32) | (u64::from(low) << 16) | u64::from(high))
    }
}

/// Only the title's settings manager publishes this value (`+0x230`). Hardware
/// I/O stays on the output threads, even when the title stops issuing requests.
pub(crate) fn set_feedback_strength(strength: u32) {
    let previous = Feedback::current();
    let next = previous.with_strength(strength);
    if previous != next {
        GENERATION.store(next.0, Ordering::Release);
        if !next.enabled() {
            playstation::clear_triggers();
            haptics::clear_pending();
        }
        tracing::info!(
            strength,
            muted = !next.enabled(),
            "controller feedback: applied in-game Vibration & Haptics Strength"
        );
    }
}

#[cfg(test)]
pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Latest motor request. Zero is an empty mailbox, distinct from an
/// explicit stop. A stale request resolves to a stop at the output device.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Motors(pub(super) u64);

impl Motors {
    pub(super) fn at(self, now: Feedback) -> (u16, u16) {
        if now.enabled() && (self.0 >> 32) as u32 == (now.0 | 1) {
            ((self.0 >> 16) as u16, self.0 as u16)
        } else {
            (0, 0)
        }
    }

    #[cfg(test)]
    pub(super) fn needs_send(self, previous: &mut Feedback, now: Feedback) -> bool {
        let changed = *previous != now;
        *previous = now;
        changed || self.0 != 0
    }
}

/// Physical motor delivery owner for a single pad slot and feedback generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum MotorRoute {
    /// No active motor sink (muted, disconnected, or unassigned).
    #[default]
    None,
    /// DualSense 4-channel USB audio haptics endpoint owns the actuators;
    /// fallback motors must remain strictly off.
    UsbHaptics,
    /// Native PlayStation HID rumble owns the pad's motors.
    PlayStationHid(u64),
    /// XInput rumble API owns the physical pad's motors.
    XInput(usize),
    /// GameInput / SDL fallback rumble API owns the physical pad's motors.
    GameInput(usize),
}

/// Live routing inputs for selecting a single fallback motor owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PadRouteInputs {
    pub(super) feedback: Feedback,
    pub(super) connected: bool,
    pub(super) usb_haptics_active: bool,
    pub(super) ps_hid_id: Option<u64>,
    pub(super) xinput_slot: Option<usize>,
    pub(super) gameinput_slot: Option<usize>,
}

/// Selects at most one delivery owner per physical pad and generation.
/// Active DualSense USB audio haptics always suppresses fallback motors.
/// If both GameInput and XInput identities are reported for the same physical
/// pad, only GameInput is chosen so both APIs never drive the same motors.
pub(super) fn resolve_motor_route(inputs: PadRouteInputs) -> MotorRoute {
    if !inputs.feedback.enabled() || !inputs.connected {
        return MotorRoute::None;
    }
    if inputs.usb_haptics_active {
        return MotorRoute::UsbHaptics;
    }
    if let Some(id) = inputs.ps_hid_id {
        return MotorRoute::PlayStationHid(id);
    }
    if let Some(slot) = inputs.gameinput_slot {
        return MotorRoute::GameInput(slot);
    }
    if let Some(slot) = inputs.xinput_slot {
        return MotorRoute::XInput(slot);
    }
    MotorRoute::None
}

/// Tracks the active fallback motor route for one physical pad slot.
/// Stops the old motor owner with `(0, 0)` BEFORE switching routes or
/// generations (USB connect, endpoint loss, mute, hot-unplug, or API handoff).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FallbackRouteState {
    owner: MotorRoute,
    generation: Feedback,
    last_sent: (u16, u16),
}

impl Default for FallbackRouteState {
    fn default() -> Self {
        Self {
            owner: MotorRoute::None,
            generation: Feedback::INITIAL,
            last_sent: (0, 0),
        }
    }
}

impl FallbackRouteState {
    #[cfg(test)]
    pub(super) fn owner(&self) -> MotorRoute {
        self.owner
    }

    #[cfg(test)]
    pub(super) fn apply(
        &mut self,
        inputs: PadRouteInputs,
        motors: (u16, u16),
        stop: impl FnMut(MotorRoute),
        send: impl FnMut(MotorRoute, u16, u16),
    ) {
        self.apply_dedup(inputs, motors, true, stop, send);
    }

    pub(super) fn apply_dedup(
        &mut self,
        inputs: PadRouteInputs,
        motors: (u16, u16),
        force_send: bool,
        mut stop: impl FnMut(MotorRoute),
        mut send: impl FnMut(MotorRoute, u16, u16),
    ) {
        let next = resolve_motor_route(inputs);
        if self.owner != next || self.generation != inputs.feedback {
            let old = self.owner;
            if old != MotorRoute::None && old != MotorRoute::UsbHaptics {
                stop(old);
            }
            self.owner = next;
            self.generation = inputs.feedback;
            self.last_sent = (0, 0);
        }
        if !inputs.feedback.enabled() {
            return;
        }
        match self.owner {
            MotorRoute::None | MotorRoute::UsbHaptics => {}
            owner => {
                if motors != self.last_sent
                    || (force_send && (motors != (0, 0) || self.last_sent != (0, 0)))
                {
                    send(owner, motors.0, motors.1);
                    self.last_sent = motors;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonzero_strength_preserves_title_levels_and_invalid_values_do_nothing() {
        let initial = Feedback::default();
        let request = initial.motors(0x9876, 0xabcd);
        for strength in 1..=10 {
            assert_eq!(
                request.at(initial.with_strength(strength)),
                (0x9876, 0xabcd)
            );
        }
        let muted = initial.with_strength(0);
        assert_eq!(muted.with_strength(0), muted);
        assert_eq!(muted.with_strength(11), muted);
        assert_eq!(initial.with_strength(u32::MAX), initial);
    }

    #[test]
    fn queued_and_held_requests_cannot_replay_after_mute() {
        let initial = Feedback::default();
        let request = initial.motors(1, u16::MAX);
        let muted = initial.with_strength(0);
        let resumed = muted.with_strength(1);
        assert_eq!(request.at(muted), (0, 0));
        assert_eq!(request.at(resumed), (0, 0));
        assert_eq!(muted.motors(1, 1).at(resumed), (0, 0));
        assert_eq!(resumed.motors(1, 2).at(resumed), (1, 2));
    }

    #[test]
    fn worker_sends_one_stop_even_without_another_title_request() {
        let mut seen = Feedback::default();
        let muted = seen.with_strength(0);
        let empty = Motors::default();
        assert!(empty.needs_send(&mut seen, muted));
        assert_eq!(empty.at(muted), (0, 0));
        assert!(!empty.needs_send(&mut seen, muted));
        let resumed = muted.with_strength(10);
        assert!(empty.needs_send(&mut seen, resumed));
        assert!(resumed.motors(0, 0).needs_send(&mut seen, resumed));
    }

    #[test]
    fn fallback_route_enforces_single_owner_and_stops_old_motors_before_switching() {
        #[derive(Debug, Eq, PartialEq)]
        enum Event {
            Stop(MotorRoute),
            Send(MotorRoute, u16, u16),
        }

        let mut state = FallbackRouteState::default();
        let step = |state: &mut FallbackRouteState, inputs: PadRouteInputs, motors: (u16, u16)| {
            let events = std::cell::RefCell::new(Vec::new());
            state.apply(
                inputs,
                motors,
                |old| events.borrow_mut().push(Event::Stop(old)),
                |owner, lo, hi| events.borrow_mut().push(Event::Send(owner, lo, hi)),
            );
            events.into_inner()
        };

        let gen0 = Feedback::default();
        // Duplicate XInput + GameInput identities for one physical pad: only GameInput wins.
        let dup_inputs = PadRouteInputs {
            feedback: gen0,
            connected: true,
            usb_haptics_active: false,
            ps_hid_id: None,
            xinput_slot: Some(0),
            gameinput_slot: Some(0),
        };
        assert_eq!(
            step(&mut state, dup_inputs, (1234, 5678)),
            vec![Event::Send(MotorRoute::GameInput(0), 1234, 5678)]
        );
        assert_eq!(state.owner(), MotorRoute::GameInput(0));

        // API handoff (GameInput -> XInput): stops GameInput (0, 0) BEFORE sending to XInput.
        let xinput_only = PadRouteInputs {
            gameinput_slot: None,
            ..dup_inputs
        };
        assert_eq!(
            step(&mut state, xinput_only, (2000, 3000)),
            vec![
                Event::Stop(MotorRoute::GameInput(0)),
                Event::Send(MotorRoute::XInput(0), 2000, 3000),
            ]
        );
        assert_eq!(state.owner(), MotorRoute::XInput(0));

        // API handoff (XInput -> PlayStationHid): stops XInput BEFORE sending to HID.
        let ps_hid = PadRouteInputs {
            ps_hid_id: Some(42),
            ..xinput_only
        };
        assert_eq!(
            step(&mut state, ps_hid, (4000, 5000)),
            vec![
                Event::Stop(MotorRoute::XInput(0)),
                Event::Send(MotorRoute::PlayStationHid(42), 4000, 5000),
            ]
        );
        assert_eq!(state.owner(), MotorRoute::PlayStationHid(42));

        // DualSense USB audio endpoint connects: stops HID fallback and suppresses all fallback motors.
        let usb_on = PadRouteInputs {
            usb_haptics_active: true,
            ..ps_hid
        };
        assert_eq!(
            step(&mut state, usb_on, (65520, 65520)),
            vec![Event::Stop(MotorRoute::PlayStationHid(42))]
        );
        assert_eq!(state.owner(), MotorRoute::UsbHaptics);

        // While USB audio endpoint is active, no fallback motors are delivered.
        assert!(step(&mut state, usb_on, (50000, 50000)).is_empty());

        // Endpoint loss: transitions cleanly back to fallback single owner.
        assert_eq!(
            step(&mut state, xinput_only, (8000, 9000)),
            vec![Event::Send(MotorRoute::XInput(0), 8000, 9000)]
        );
        assert_eq!(state.owner(), MotorRoute::XInput(0));

        // Mute: stops XInput before switching to None; stale motors cannot send.
        let muted = gen0.with_strength(0);
        assert_eq!(
            step(
                &mut state,
                PadRouteInputs {
                    feedback: muted,
                    ..xinput_only
                },
                (9999, 9999),
            ),
            vec![Event::Stop(MotorRoute::XInput(0))]
        );
        assert_eq!(state.owner(), MotorRoute::None);

        // Unmute with stale gen0 request resolved to (0, 0): no replay.
        let resumed = muted.with_strength(10);
        let stale_req = gen0.motors(65520, 65520);
        assert!(
            step(
                &mut state,
                PadRouteInputs {
                    feedback: resumed,
                    ..xinput_only
                },
                stale_req.at(resumed),
            )
            .is_empty()
        );
        assert_eq!(state.owner(), MotorRoute::XInput(0));

        // Fresh motor request on resumed generation succeeds, then hot-unplug stops it.
        let fresh_req = resumed.motors(1111, 2222);
        assert_eq!(
            step(
                &mut state,
                PadRouteInputs {
                    feedback: resumed,
                    ..xinput_only
                },
                fresh_req.at(resumed),
            ),
            vec![Event::Send(MotorRoute::XInput(0), 1111, 2222)]
        );

        assert_eq!(
            step(
                &mut state,
                PadRouteInputs {
                    feedback: resumed,
                    connected: false,
                    ..xinput_only
                },
                (3333, 4444),
            ),
            vec![Event::Stop(MotorRoute::XInput(0))]
        );
        assert_eq!(state.owner(), MotorRoute::None);
    }
}
