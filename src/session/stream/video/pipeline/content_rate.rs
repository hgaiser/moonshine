//! The frame rate the content has, for the encoder's budget of each frame.
//!
//! The encoder gives each frame its bitrate divided by the frame rate it was made for, with a
//! buffer of one frame. Frames come only when the screen changes, so content at 30 fps in a
//! 60 fps stream would get half of the stream's bitrate. [`ContentRate`] counts the frames of
//! each second and tells the encoder the rate it gets, at least half of the stream's, so one
//! frame takes at most twice its share: a mostly still screen does not send a second's worth of
//! bits in one frame.

use std::time::{Duration, Instant};

/// How long each count of frames lasts.
const WINDOW: Duration = Duration::from_secs(1);

/// The rate the encoder is told is at least the stream's divided by this.
const MAX_STRETCH: u32 = 2;

/// A rate that differs less than this share from the one the encoder has is not sent.
const HYSTERESIS: f64 = 0.1;

/// Counts the frames that come to the encoder.
pub(super) struct ContentRate {
	/// The stream's frame rate, in mHz.
	stream_mhz: u32,
	/// The rate the encoder budgets for now, in mHz.
	encoder_mhz: u32,
	window_start: Instant,
	frames: u32,
}

impl ContentRate {
	/// For an encoder that was made for `stream_mhz`.
	pub fn new(stream_mhz: u32, now: Instant) -> Self {
		Self {
			stream_mhz,
			encoder_mhz: stream_mhz,
			window_start: now,
			frames: 0,
		}
	}

	/// A frame came at `now`. Returns the rate, in mHz, to budget the frames for from now on,
	/// when it changed.
	pub fn frame(&mut self, now: Instant) -> Option<u32> {
		self.frames += 1;
		let elapsed = now.saturating_duration_since(self.window_start);
		if elapsed < WINDOW {
			return None;
		}
		let measured = (f64::from(self.frames) * 1000.0 / elapsed.as_secs_f64()).round() as u32;
		self.window_start = now;
		self.frames = 0;
		let mut rate = measured.clamp(self.stream_mhz / MAX_STRETCH, self.stream_mhz);
		// Near the stream's own rate, the encoder goes back to it exactly.
		if f64::from(rate) >= (1.0 - HYSTERESIS) * f64::from(self.stream_mhz) {
			rate = self.stream_mhz;
		}
		let change = (f64::from(rate) - f64::from(self.encoder_mhz)).abs() / f64::from(self.encoder_mhz);
		if rate == self.encoder_mhz || change < HYSTERESIS && rate != self.stream_mhz {
			return None;
		}
		self.encoder_mhz = rate;
		Some(rate)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Frames at `hz` for `seconds` from `start`; the last rate set.
	fn feed(rate: &mut ContentRate, start: Instant, hz: f64, seconds: f64) -> Option<u32> {
		let mut last = None;
		let count = (hz * seconds) as u32;
		for i in 1..=count {
			let at = start + Duration::from_secs_f64(f64::from(i) / hz);
			if let Some(mhz) = rate.frame(at) {
				last = Some(mhz);
			}
		}
		last
	}

	#[test]
	fn content_at_the_stream_rate_changes_nothing() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60_000, start);
		assert_eq!(feed(&mut rate, start, 60.0, 10.0), None);
	}

	#[test]
	fn content_at_half_the_rate_gets_twice_the_budget() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60_000, start);
		let set = feed(&mut rate, start, 30.0, 3.0).unwrap();
		assert!((29_000..=31_000).contains(&set), "{set}");
	}

	#[test]
	fn a_quiet_screen_gets_at_most_twice_the_budget() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60_000, start);
		assert_eq!(feed(&mut rate, start, 5.0, 4.0), Some(30_000));
	}

	#[test]
	fn small_swings_are_not_sent() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60_000, start);
		assert_eq!(feed(&mut rate, start, 56.0, 5.0), None);
	}

	#[test]
	fn the_rate_goes_back_to_the_streams() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60_000, start);
		assert!(feed(&mut rate, start, 30.0, 3.0).is_some());
		assert_eq!(feed(&mut rate, start + Duration::from_secs(3), 58.0, 3.0), Some(60_000));
	}
}
