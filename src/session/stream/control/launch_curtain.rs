//! The launch curtain (control message 0x5548, host to client): where the start of the app is,
//! so a client that asked with `rlLaunchCurtain=1` can cover the stream until the app's window
//! is up.
//!
//! The host waits for an app window to take the focus in the compositor. Until then it sends
//! "waiting for the window" every [`REPEAT`], so a client that hears nothing for long knows that
//! the host is gone. A window gives "ready", and no window within [`TIMEOUT`] gives "timed out";
//! both lift the curtain, and nothing more is sent.
//!
//! The message, little-endian: version u8 (1), phase u8, flags u8, prompt kind u8, sequence u32
//! (one more for each message), milliseconds since the start u32, launcher length u8, title
//! length u16, reason length u16, then the launcher, the title and the reason in UTF-8.

use std::time::{Duration, Instant};

/// Control message type of the curtain's state.
pub const LAUNCH_CURTAIN_MESSAGE: u16 = 0x5548;

/// How often the state goes again while the curtain is down.
const REPEAT: Duration = Duration::from_secs(2);

/// How long the host waits for the app's window.
const TIMEOUT: Duration = Duration::from_secs(90);

/// What the host tells when no window came up in time.
const TIMEOUT_REASON: &str = "The app showed no window within 90 seconds.";

/// Where the start is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
	/// The app runs, and its window is not up yet.
	WaitingWindow = 2,
	/// An app window has the focus.
	Ready = 5,
	/// No window came up in time.
	TimedOut = 7,
}

/// Bits of the flags.
mod flags {
	/// The app's window was seen.
	pub const WINDOW_SEEN: u8 = 0x02;
	/// The player may lift the curtain on the client.
	pub const DISMISSIBLE: u8 = 0x08;
}

/// The curtain of one stream.
pub struct LaunchCurtain {
	started: Instant,
	sequence: u32,
	last_sent: Option<Instant>,
	lifted: bool,
}

impl LaunchCurtain {
	pub fn new(started: Instant) -> Self {
		Self {
			started,
			sequence: 0,
			last_sent: None,
			lifted: false,
		}
	}

	/// The message to send now, if any, while the client is connected. `focused` tells whether
	/// an app window has the focus.
	pub fn poll(&mut self, focused: bool, now: Instant) -> Option<Vec<u8>> {
		if self.lifted {
			return None;
		}
		let elapsed = now.saturating_duration_since(self.started);
		let (phase, flags, reason) = if focused {
			// The host cannot tell a resumed app from a window that was up before the client
			// connected: both are only ready.
			(Phase::Ready, flags::WINDOW_SEEN, "")
		} else if elapsed >= TIMEOUT {
			(Phase::TimedOut, 0, TIMEOUT_REASON)
		} else if self
			.last_sent
			.is_none_or(|sent| now.saturating_duration_since(sent) >= REPEAT)
		{
			(Phase::WaitingWindow, flags::DISMISSIBLE, "")
		} else {
			return None;
		};
		self.lifted = phase != Phase::WaitingWindow;
		self.last_sent = Some(now);
		let message = encode(phase, flags, self.sequence, elapsed, reason);
		self.sequence = self.sequence.wrapping_add(1);
		Some(message)
	}
}

fn encode(phase: Phase, flags: u8, sequence: u32, elapsed: Duration, reason: &str) -> Vec<u8> {
	let elapsed_ms = u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX);
	let mut message = vec![1, phase as u8, flags, 0];
	message.extend_from_slice(&sequence.to_le_bytes());
	message.extend_from_slice(&elapsed_ms.to_le_bytes());
	// No launcher and no title.
	message.extend_from_slice(&[0, 0, 0]);
	message.extend_from_slice(&(reason.len() as u16).to_le_bytes());
	message.extend_from_slice(reason.as_bytes());
	message
}

#[cfg(test)]
mod tests {
	use super::*;

	const SECOND: Duration = Duration::from_secs(1);

	fn phase(message: &[u8]) -> (u8, u8, u32) {
		(
			message[1],
			message[2],
			u32::from_le_bytes(message[4..8].try_into().unwrap()),
		)
	}

	#[test]
	fn the_curtain_waits_for_the_window() {
		let start = Instant::now();
		let mut curtain = LaunchCurtain::new(start);
		let first = curtain.poll(false, start).expect("a first state");
		assert_eq!(first.len(), 17);
		assert_eq!(phase(&first), (2, flags::DISMISSIBLE, 0));
		// The state repeats every two seconds, and not more often.
		assert_eq!(curtain.poll(false, start + SECOND), None);
		let again = curtain.poll(false, start + 2 * SECOND).expect("a repeat");
		assert_eq!(phase(&again), (2, flags::DISMISSIBLE, 1));
		assert_eq!(u32::from_le_bytes(again[8..12].try_into().unwrap()), 2000);
		// The window lifts the curtain, and then nothing more goes.
		let ready = curtain.poll(true, start + 3 * SECOND).expect("ready");
		assert_eq!(phase(&ready), (5, flags::WINDOW_SEEN, 2));
		assert_eq!(curtain.poll(true, start + 10 * SECOND), None);
	}

	#[test]
	fn a_running_app_lifts_the_curtain_at_once() {
		let start = Instant::now();
		let mut curtain = LaunchCurtain::new(start);
		let ready = curtain.poll(true, start).expect("ready");
		assert_eq!(phase(&ready), (5, flags::WINDOW_SEEN, 0));
	}

	#[test]
	fn no_window_times_out_with_a_reason() {
		let start = Instant::now();
		let mut curtain = LaunchCurtain::new(start);
		curtain.poll(false, start);
		let timed_out = curtain.poll(false, start + TIMEOUT).expect("timed out");
		assert_eq!(timed_out[1], 7);
		let reason_length = usize::from(u16::from_le_bytes([timed_out[15], timed_out[16]]));
		assert_eq!(&timed_out[17..], TIMEOUT_REASON.as_bytes());
		assert_eq!(reason_length, TIMEOUT_REASON.len());
		assert_eq!(curtain.poll(true, start + TIMEOUT + SECOND), None);
	}
}
