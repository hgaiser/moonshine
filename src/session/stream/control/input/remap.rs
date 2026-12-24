//! Hold-to-Home button remapping for gamepads.
//!
//! When enabled, holding the Back/Select button for a given duration emits the
//! Home/Guide button instead of Back, as a brief tap. A short tap (released
//! before the threshold) still emits Back.
//! NOTE: since Back is withheld until either released or the threshold is
//! reached, you can't hold the Back button.
//!
//! The state machine is driven by two paths: `apply()` on every input event,
//! and `advance()` on a timer when deadlines fire. `source_pressed` is tracked
//! internally so `advance()` can resolve transitions without stale flags.
//!
//! A client can report Back as held when it is not: Moonlight's quit combo includes Back, and
//! a client that missed its release says so in its next connection, until Back is pressed and
//! released again. See [`Source`].

use std::time::{Duration, Instant};

use super::gamepad::GamepadConfig;

/// Transition that occurred during the last [`HoldToHome::apply`] or
/// [`HoldToHome::advance`] call. Used by the caller to react to state changes
/// (e.g. fire a rumble pulse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldTransition {
	/// No notable transition.
	None,
	/// Home/Guide was just activated (Pending -> HomeHeld).
	HomeActivated,
}

/// Moonlight button flags relevant to the remap.
pub const BACK_FLAG: u32 = 0x0020;
pub const SPECIAL_FLAG: u32 = 0x0400;

/// How long the synthesised source-button tap is held when the button is
/// released before the hold threshold, so games reliably register it.
const TAP_DURATION: Duration = Duration::from_millis(100);

/// How long Home/Guide is held once the threshold is reached. It does not follow the source
/// button: with Home held, Steam takes every other button as a shortcut.
const HOME_DURATION: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
	/// Source button not active; nothing pending.
	Inactive,
	/// Source button held, waiting to see if it becomes a hold. Source bit is withheld.
	Pending { deadline: Instant },
	/// Threshold reached; Home/Guide is being emitted until `release_at`.
	HomeTapping { release_at: Instant },
	/// Source released early; emitting a brief source tap until `release_at`.
	Tapping { release_at: Instant },
}

/// Whether the client's word on the source button counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
	/// Nothing but a pad at rest since the client connected. Moonlight sends such an update by
	/// itself with each arrival, so it does not tell that the source is released.
	Unknown,
	/// The source is what the client says.
	Trusted,
	/// The source does not count until the client reports it released.
	Ignored,
}

impl Source {
	/// The next state, for an update with the source `held` or not, and with `other` input or not.
	fn next(self, held: bool, other: bool) -> Self {
		match (self, held) {
			// A press comes in an update of its own; a stale one comes with the first other input.
			(Self::Unknown, true) if other => Self::Ignored,
			(Self::Unknown, false) if !other => Self::Unknown,
			(Self::Ignored, true) => Self::Ignored,
			_ => Self::Trusted,
		}
	}
}

/// Per-gamepad remap state machine.
pub struct HoldToHome {
	/// Back button mask, or `None` when the remap is disabled.
	source_mask: Option<u32>,
	hold: Duration,
	state: State,
	/// Whether the source button was last seen pressed. Updated on every `apply()`.
	source_pressed: bool,
	/// Whether the source button counts.
	source: Source,
	/// Whether to drop the physical Home/Guide button from passthrough.
	suppress_home: bool,
	/// The last passthrough flags (all buttons except source and optionally Home).
	/// Stored so `advance()` can reuse them when the timer fires, preserving
	/// other button state that might not be re-sent by the client.
	last_passthrough: u32,
}

impl HoldToHome {
	pub fn new(config: &GamepadConfig) -> Self {
		// The remap always targets the Back/Select button; a zero hold disables it.
		let source_mask = (config.home_button.hold_ms != 0).then_some(BACK_FLAG);

		Self {
			source_mask,
			hold: Duration::from_millis(config.home_button.hold_ms),
			state: State::Inactive,
			source_pressed: false,
			source: Source::Unknown,
			suppress_home: config.home_button.suppress_home,
			last_passthrough: 0,
		}
	}

	/// Start over for a client that reconnected.
	pub fn reconnect(&mut self) {
		self.state = State::Inactive;
		self.source_pressed = false;
		self.source = Source::Unknown;
		self.last_passthrough = 0;
	}

	/// Process incoming button flags at time `now`, returning the flags that
	/// should actually be applied to the gamepad and any transition that occurred.
	/// `axes_moved` is whether a stick or trigger is away from its rest position.
	pub fn apply(&mut self, flags: u32, axes_moved: bool, now: Instant) -> (u32, HoldTransition) {
		let source_mask = match self.source_mask {
			Some(mask) => mask,
			// Disabled: pass through untouched.
			None => return (flags, HoldTransition::None),
		};

		let source_held = flags & source_mask != 0;
		self.source = self.source.next(source_held, axes_moved || flags & !source_mask != 0);
		let source_pressed = source_held && self.source == Source::Trusted;
		self.source_pressed = source_pressed;
		// We manage the source bit ourselves; never pass the raw source bit through.
		// Optionally suppress the physical Home/Guide button too.
		let passthrough = if self.suppress_home {
			flags & !source_mask & !SPECIAL_FLAG
		} else {
			flags & !source_mask
		};
		self.last_passthrough = passthrough;

		match self.state {
			State::Inactive => {
				if source_pressed {
					self.state = State::Pending {
						deadline: now + self.hold,
					};
				}
				(passthrough, HoldTransition::None)
			},
			State::Pending { deadline } => {
				if !source_pressed {
					// Released before the threshold: emit a brief source tap.
					self.state = State::Tapping {
						release_at: now + TAP_DURATION,
					};
					(passthrough | source_mask, HoldTransition::None)
				} else if now >= deadline {
					self.press_home(now);
					(passthrough | SPECIAL_FLAG, HoldTransition::HomeActivated)
				} else {
					(passthrough, HoldTransition::None)
				}
			},
			State::HomeTapping { release_at } => {
				if now >= release_at {
					self.state = State::Inactive;
					(passthrough, HoldTransition::None)
				} else {
					(passthrough | SPECIAL_FLAG, HoldTransition::None)
				}
			},
			State::Tapping { release_at } => {
				if now >= release_at {
					self.state = State::Inactive;
					(passthrough, HoldTransition::None)
				} else {
					// Keep the tap held until release_at, regardless of further input.
					(passthrough | source_mask, HoldTransition::None)
				}
			},
		}
	}

	/// The threshold is reached: tap Home, and ignore the source until it is released.
	fn press_home(&mut self, now: Instant) {
		self.state = State::HomeTapping {
			release_at: now + HOME_DURATION,
		};
		self.source = Source::Ignored;
	}

	/// Advance the state machine using internally tracked button state. Called
	/// by the timer task when a deadline fires. Returns the flags to apply and
	/// any transition that occurred.
	pub fn advance(&mut self, now: Instant) -> (u32, HoldTransition) {
		let source_mask = match self.source_mask {
			Some(mask) => mask,
			None => return (0, HoldTransition::None),
		};

		let passthrough = self.last_passthrough;
		match self.state {
			State::Pending { deadline } => {
				if now >= deadline && self.source_pressed {
					self.press_home(now);
					(passthrough | SPECIAL_FLAG, HoldTransition::HomeActivated)
				} else {
					(0, HoldTransition::None)
				}
			},
			State::Tapping { release_at } => {
				if now >= release_at {
					self.state = State::Inactive;
					(passthrough, HoldTransition::None)
				} else {
					(passthrough | source_mask, HoldTransition::None)
				}
			},
			State::HomeTapping { release_at } => {
				if now >= release_at {
					self.state = State::Inactive;
					(passthrough, HoldTransition::None)
				} else {
					(passthrough | SPECIAL_FLAG, HoldTransition::None)
				}
			},
			State::Inactive => (0, HoldTransition::None),
		}
	}

	/// The next time at which `advance()` should be called, or `None` if
	/// nothing is pending.
	pub fn next_deadline(&self) -> Option<Instant> {
		match self.state {
			State::Pending { deadline } => Some(deadline),
			State::Tapping { release_at } | State::HomeTapping { release_at } => Some(release_at),
			State::Inactive => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const HOLD: Duration = Duration::from_millis(500);
	const B_FLAG: u32 = 0x2000;

	fn remap() -> HoldToHome {
		let mut config = GamepadConfig::default();
		config.home_button.hold_ms = HOLD.as_millis() as u64;
		HoldToHome::new(&config)
	}

	/// Hold Back alone from `now`: Home is tapped once, and Back never shows.
	fn hold_back(remap: &mut HoldToHome, now: Instant) {
		assert_eq!(remap.apply(BACK_FLAG, false, now), (0, HoldTransition::None));
		let pressed = now + HOLD;
		assert_eq!(remap.next_deadline(), Some(pressed));
		assert_eq!(remap.advance(pressed), (SPECIAL_FLAG, HoldTransition::HomeActivated));
		let released = pressed + HOME_DURATION;
		assert_eq!(remap.next_deadline(), Some(released));
		assert_eq!(remap.advance(released), (0, HoldTransition::None));
		assert_eq!(remap.next_deadline(), None);
	}

	/// What Moonlight on an Apple TV sent after its quit combo: the arrival's empty update, then
	/// B pressed and released a few times over 8 s with Back held all along.
	#[test]
	fn a_stale_back_after_a_reconnect_is_neither_back_nor_home() {
		for reconnected in [false, true] {
			let mut remap = remap();
			let start = Instant::now();
			if reconnected {
				remap.apply(B_FLAG, false, start);
				hold_back(&mut remap, start);
				remap.reconnect();
			}
			let at = |ms| start + Duration::from_secs(10) + Duration::from_millis(ms);
			assert_eq!(remap.apply(0, false, at(0)), (0, HoldTransition::None));
			for ms in [1948, 3132, 3883, 4660, 4994, 5413, 5593, 5968] {
				let down = remap.apply(BACK_FLAG | B_FLAG, false, at(ms));
				assert_eq!(down, (B_FLAG, HoldTransition::None));
				let up = remap.apply(BACK_FLAG, false, at(ms + 60));
				assert_eq!(up, (0, HoldTransition::None));
				assert_eq!(remap.next_deadline(), None);
			}
			assert_eq!(remap.apply(0, false, at(10_527)), (0, HoldTransition::None));
			hold_back(&mut remap, at(11_000));
		}
	}

	#[test]
	fn a_stale_back_that_comes_with_a_stick_is_ignored() {
		let mut remap = remap();
		let now = Instant::now();
		remap.apply(0, false, now);
		assert_eq!(remap.apply(BACK_FLAG, true, now), (0, HoldTransition::None));
		assert_eq!(remap.apply(BACK_FLAG, false, now + 2 * HOLD), (0, HoldTransition::None));
		assert_eq!(remap.next_deadline(), None);
	}

	#[test]
	fn back_as_the_first_press_after_a_reconnect_works() {
		let mut remap = remap();
		let now = Instant::now();
		remap.reconnect();
		remap.apply(0, false, now);
		hold_back(&mut remap, now);
	}

	#[test]
	fn a_short_press_is_back() {
		let mut remap = remap();
		let now = Instant::now();
		remap.apply(0, false, now);
		remap.apply(BACK_FLAG, false, now);
		assert_eq!(remap.apply(0, false, now), (BACK_FLAG, HoldTransition::None));
		assert_eq!(remap.advance(now + TAP_DURATION), (0, HoldTransition::None));
	}

	#[test]
	fn back_pressed_with_other_input_during_play_works() {
		let mut remap = remap();
		let now = Instant::now();
		remap.apply(B_FLAG, false, now);
		remap.apply(BACK_FLAG | B_FLAG, true, now);
		assert_eq!(
			remap.advance(now + HOLD),
			(B_FLAG | SPECIAL_FLAG, HoldTransition::HomeActivated)
		);
	}

	#[test]
	fn a_long_hold_is_one_tap_of_home() {
		let mut remap = remap();
		let now = Instant::now();
		hold_back(&mut remap, now);
		let later = now + 10 * HOLD;
		assert_eq!(
			remap.apply(BACK_FLAG | B_FLAG, false, later),
			(B_FLAG, HoldTransition::None)
		);
		assert_eq!(remap.next_deadline(), None);
		remap.apply(0, false, later);
		hold_back(&mut remap, later);
	}
}
