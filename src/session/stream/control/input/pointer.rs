//! One pointer for the owner and the guests: who may move it now.
//!
//! The owner holds the pointer at first. A guest takes it when nobody used it for
//! [`GUEST_TAKES_AFTER`]; the owner takes it back as soon as it uses it. The buttons the last
//! holder still pressed are let go when another client takes the pointer, so nobody drags with
//! another client's button. The owner can also give the pointer to a guest, or take it back,
//! from the guest list (see [`PointerShare::give`]).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the pointer must be unused before a guest takes it.
pub(crate) const GUEST_TAKES_AFTER: Duration = Duration::from_secs(2);

/// The owner's client number. Guests have the numbers of the guest list, 1 and up.
pub(crate) const OWNER: u32 = 0;

/// The session's one pointer, shared by the input handlers of the owner and the guests.
#[derive(Clone, Default)]
pub(crate) struct PointerShare {
	state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
	holder: u32,
	/// When the holder used the pointer last.
	last_use: Option<Instant>,
	/// The buttons the holder pressed and did not let go yet.
	pressed: Vec<u32>,
}

/// Whether a client may use the pointer now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Claim {
	/// It may. The buttons to let go first: those of the client it took the pointer from.
	Granted { release: Vec<u32> },
	/// Another client holds it.
	Refused,
}

impl PointerShare {
	/// The client that holds the pointer.
	pub(crate) fn holder(&self) -> u32 {
		self.lock().holder
	}

	/// Give the pointer to `client` at `now`, whoever holds it. Returns the buttons to let go:
	/// those of the client that held it. The owner still takes it back when it uses it.
	pub(crate) fn give(&self, client: u32, now: Instant) -> Vec<u32> {
		let mut state = self.lock();
		if state.holder == client {
			return Vec::new();
		}
		tracing::debug!("Client {client} gets the pointer from client {}.", state.holder);
		state.holder = client;
		state.last_use = Some(now);
		std::mem::take(&mut state.pressed)
	}

	/// `client` uses the pointer at `now`.
	pub(crate) fn claim(&self, client: u32, now: Instant) -> Claim {
		let mut state = self.lock();
		if state.holder != client {
			let idle = state
				.last_use
				.is_none_or(|last| now.saturating_duration_since(last) >= GUEST_TAKES_AFTER);
			if client != OWNER && !idle {
				return Claim::Refused;
			}
			let release = std::mem::take(&mut state.pressed);
			tracing::debug!(
				"Client {client} takes the pointer from client {}, which lets go of buttons {release:?}.",
				state.holder
			);
			state.holder = client;
			state.last_use = Some(now);
			return Claim::Granted { release };
		}
		state.last_use = Some(now);
		Claim::Granted { release: Vec::new() }
	}

	/// The holder pressed or let go of `button`.
	pub(crate) fn button(&self, client: u32, button: u32, pressed: bool) {
		let mut state = self.lock();
		if state.holder != client {
			return;
		}
		state.pressed.retain(|&held| held != button);
		if pressed {
			state.pressed.push(button);
		}
	}

	/// `client` leaves: the owner holds the pointer again. Returns the buttons to let go.
	pub(crate) fn leave(&self, client: u32) -> Vec<u32> {
		let mut state = self.lock();
		if state.holder != client || client == OWNER {
			return Vec::new();
		}
		state.holder = OWNER;
		state.last_use = None;
		std::mem::take(&mut state.pressed)
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}
}

/// A position on a guest's screen of `screen` size, on the output of `output` size: the guest's
/// stream is `stream` in size and shows the output in the middle, with black bars where the
/// shapes differ (see `pixelforge::converter::fit`). A position on a bar goes to the nearest
/// edge.
pub(crate) fn guest_point(
	(x, y): (f64, f64),
	screen: (f64, f64),
	stream: (u32, u32),
	output: (u32, u32),
) -> (f64, f64) {
	let (rect_x, rect_y, rect_width, rect_height) = pixelforge::converter::fit(output, stream);
	let along = |value: f64, screen: f64, stream: u32, start: u32, length: u32, output: u32| {
		let on_stream = if screen > 0.0 {
			value / screen * f64::from(stream)
		} else {
			value
		};
		let within = ((on_stream - f64::from(start)) / f64::from(length.max(1))).clamp(0.0, 1.0);
		within * f64::from(output)
	};
	(
		along(x, screen.0, stream.0, rect_x, rect_width, output.0),
		along(y, screen.1, stream.1, rect_y, rect_height, output.1),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_guest_waits_until_the_pointer_is_unused() {
		let share = PointerShare::default();
		let guest = 1;
		let start = Instant::now();
		assert_eq!(share.claim(OWNER, start), Claim::Granted { release: vec![] });
		assert_eq!(share.claim(guest, start + Duration::from_secs(1)), Claim::Refused);
		assert_eq!(
			share.claim(guest, start + GUEST_TAKES_AFTER),
			Claim::Granted { release: vec![] }
		);
		// While the guest uses it, another guest waits too.
		let other = 2;
		assert_eq!(share.claim(other, start + Duration::from_secs(3)), Claim::Refused);
	}

	#[test]
	fn an_unused_pointer_goes_to_a_guest_at_once() {
		let share = PointerShare::default();
		let guest = 1;
		assert_eq!(share.claim(guest, Instant::now()), Claim::Granted { release: vec![] });
	}

	#[test]
	fn the_owner_takes_the_pointer_back_and_the_guests_buttons_go() {
		let share = PointerShare::default();
		let guest = 1;
		let start = Instant::now();
		assert!(matches!(share.claim(guest, start), Claim::Granted { .. }));
		share.button(guest, 0x110, true);
		share.button(guest, 0x111, true);
		share.button(guest, 0x111, false);
		// Only the holder's buttons count.
		share.button(OWNER, 0x112, true);
		assert_eq!(
			share.claim(OWNER, start + Duration::from_millis(10)),
			Claim::Granted { release: vec![0x110] }
		);
		assert_eq!(share.claim(guest, start + Duration::from_millis(20)), Claim::Refused);
	}

	#[test]
	fn a_leaving_guest_gives_the_pointer_back() {
		let share = PointerShare::default();
		let guest = 1;
		let now = Instant::now();
		assert!(matches!(share.claim(guest, now), Claim::Granted { .. }));
		share.button(guest, 0x110, true);
		assert_eq!(share.leave(guest), vec![0x110]);
		assert_eq!(share.leave(guest), Vec::<u32>::new());
		assert_eq!(share.claim(OWNER, now), Claim::Granted { release: vec![] });
	}

	#[test]
	fn the_owner_gives_the_pointer_and_takes_it_back() {
		let share = PointerShare::default();
		let start = Instant::now();
		assert!(matches!(share.claim(OWNER, start), Claim::Granted { .. }));
		share.button(OWNER, 0x110, true);
		// Given, a guest holds it at once, and another guest waits.
		assert_eq!(share.give(1, start), vec![0x110]);
		assert_eq!(share.holder(), 1);
		assert_eq!(share.claim(1, start), Claim::Granted { release: vec![] });
		assert_eq!(share.claim(2, start + Duration::from_secs(1)), Claim::Refused);
		share.button(1, 0x111, true);
		assert_eq!(share.give(OWNER, start), vec![0x111]);
		assert_eq!(share.holder(), OWNER);
		assert_eq!(share.give(OWNER, start), Vec::<u32>::new());
	}

	#[test]
	fn a_guest_position_skips_the_bars() {
		// A 4:3 guest of a 16:9 output: 1024x576 between bars of 96 rows.
		let stream = (1024, 768);
		let output = (1920, 1080);
		let screen = (1024.0, 768.0);
		assert_eq!(guest_point((0.0, 96.0), screen, stream, output), (0.0, 0.0));
		assert_eq!(guest_point((512.0, 384.0), screen, stream, output), (960.0, 540.0));
		assert_eq!(guest_point((1024.0, 672.0), screen, stream, output), (1920.0, 1080.0));
		// On a bar: the nearest edge.
		assert_eq!(guest_point((512.0, 10.0), screen, stream, output), (960.0, 0.0));
		// A screen of another scale than the stream: the same place.
		assert_eq!(
			guest_point((256.0, 192.0), (512.0, 384.0), stream, output),
			(960.0, 540.0)
		);
	}
}
