//! Phase lock: frames are timed to reach the client a little before its display shows the
//! next refresh.
//!
//! The host and the client display run on separate clocks. Without help, frames reach the
//! client at a phase that drifts, so each frame waits from nothing to a whole refresh before it
//! is shown. A client measures this wait (its *slack*) and reports it twice a second (0x5530).
//! [`PhaseLock`] then moves the compositor's frame callbacks, which pace the apps, so the
//! earliest frames keep a small margin, and runs them at a whole multiple of the client's
//! refresh period.

use std::time::Duration;

use ferriscope::FramePacing;

/// A client's slack report.
pub const PHASE_REPORT_MESSAGE: u16 = 0x5530;

/// The slack the earliest frames keep before the client's display takes a frame.
const MARGIN_NS: f64 = 2_000_000.0;
/// The share of the phase error that one report corrects.
const PHASE_GAIN: f64 = 0.25;
/// The share of the phase correction that becomes a change of the interval, so a steady
/// drift between the clocks stops needing corrections.
const RATE_GAIN: f64 = 0.25;
/// The largest change of the interval for clock drift, as a fraction.
const MAX_TRIM: f64 = 0.002;
/// The largest difference between the stream's interval and a whole number of client
/// refreshes for which the lock runs, as a fraction.
const MAX_MISMATCH: f64 = 0.02;

/// Slack statistics of the frames a client showed in one window (0x5530).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
	/// Frames in the window.
	pub frames: u16,
	/// The client's refresh period, in nanoseconds.
	pub period_ns: u32,
	/// The slack of the earliest tenth of frames, negative when they were late.
	pub lead_ns: i32,
	/// How far the slack spreads, from the 10th to the 90th percentile.
	pub spread_ns: u32,
}

impl Report {
	/// Parses version u8 (1), reserved u8, frames u16, period u32, lead i32, spread u32, all
	/// little-endian. A longer body is accepted. A period outside 24 to 500 Hz, no frames, or
	/// a lead or spread larger than a period is refused.
	/// Whether `body` is the release: version 1 and every other byte of the report 0. The
	/// client stops timing frames to its display (it turned the lock off, or uses VRR).
	pub fn is_release(body: &[u8]) -> bool {
		body.len() >= 16 && body[0] == 1 && body[1..16].iter().all(|&byte| byte == 0)
	}

	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 16 || body[0] != 1 {
			return None;
		}
		let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().expect("four bytes"));
		let report = Self {
			frames: u16::from_le_bytes([body[2], body[3]]),
			period_ns: word(4),
			lead_ns: word(8) as i32,
			spread_ns: word(12),
		};
		let valid = (2_000_000..=41_700_000).contains(&report.period_ns)
			&& report.frames > 0
			&& report.lead_ns.unsigned_abs() <= report.period_ns
			&& report.spread_ns <= report.period_ns;
		valid.then_some(report)
	}
}

/// Turns reports into the compositor's frame pacing.
#[derive(Debug, Default)]
pub struct PhaseLock {
	/// The change of the interval for the drift between the clocks, in nanoseconds.
	trim_ns: f64,
	/// The interval the trim belongs to; a new one starts the trim over.
	base_ns: f64,
}

impl PhaseLock {
	pub fn new() -> Self {
		Self::default()
	}

	/// The pacing for `report`, with the stream at `rate_millihz`. `None` when the stream's
	/// rate is no whole multiple of the client's refresh: frames then cannot keep one phase.
	pub fn update(&mut self, report: &Report, rate_millihz: u32) -> Option<FramePacing> {
		if rate_millihz == 0 {
			return None;
		}
		let stream_ns = 1e12 / f64::from(rate_millihz);
		let period = f64::from(report.period_ns);
		let refreshes = (stream_ns / period).round().max(1.0);
		let base = refreshes * period;
		if (base - stream_ns).abs() > stream_ns * MAX_MISMATCH {
			return None;
		}
		if base != self.base_ns {
			self.base_ns = base;
			self.trim_ns = 0.0;
		}

		// Keep the earliest frames at the margin, or further when the slack spreads widely.
		let target = MARGIN_NS.max(f64::from(report.spread_ns) / 4.0).min(period / 3.0);
		// Frames with more slack than the target can come later.
		let error = f64::from(report.lead_ns) - target;
		let shift = (error * PHASE_GAIN).clamp(-period / 8.0, period / 8.0);
		// Spread over the window's frames, a steady shift is a drift of the interval.
		let frames = f64::from(report.frames) / refreshes;
		self.trim_ns = (self.trim_ns + shift * RATE_GAIN / frames.max(1.0)).clamp(-base * MAX_TRIM, base * MAX_TRIM);
		Some(FramePacing {
			interval: Some(Duration::from_nanos((base + self.trim_ns).round() as u64)),
			shift_ns: shift.round() as i64,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn report(frames: u16, period_ns: u32, lead_ns: i32, spread_ns: u32) -> Vec<u8> {
		let mut body = vec![1, 0];
		body.extend(frames.to_le_bytes());
		body.extend(period_ns.to_le_bytes());
		body.extend(lead_ns.to_le_bytes());
		body.extend(spread_ns.to_le_bytes());
		body
	}

	#[test]
	fn an_empty_report_is_the_release() {
		let mut body = vec![1];
		body.extend([0; 15]);
		assert!(Report::is_release(&body));
		assert_eq!(Report::parse(&body), None);
		body[0] = 2;
		assert!(!Report::is_release(&body));
		assert!(!Report::is_release(&report(1, 16_666_667, 0, 0)));
		assert!(!Report::is_release(&[1; 8]));
	}

	#[test]
	fn reports_parse() {
		assert_eq!(
			Report::parse(&report(30, 16_666_667, -500_000, 2_000_000)),
			Some(Report {
				frames: 30,
				period_ns: 16_666_667,
				lead_ns: -500_000,
				spread_ns: 2_000_000
			})
		);
		assert_eq!(Report::parse(&report(0, 16_666_667, 0, 0)), None);
		assert_eq!(Report::parse(&report(30, 1_000_000, 0, 0)), None);
		assert_eq!(Report::parse(&report(30, 16_666_667, 17_000_000, 0)), None);
		assert_eq!(Report::parse(&report(30, 16_666_667, 0, 0)[..15]), None);
	}

	#[test]
	fn early_frames_come_later_and_late_frames_earlier() {
		let mut lock = PhaseLock::new();
		let early = Report::parse(&report(30, 16_666_667, 6_000_000, 1_000_000)).unwrap();
		let pacing = lock.update(&early, 60_000).unwrap();
		assert_eq!(pacing.shift_ns, 1_000_000);
		let late = Report::parse(&report(30, 16_666_667, -2_000_000, 1_000_000)).unwrap();
		assert_eq!(lock.update(&late, 60_000).unwrap().shift_ns, -1_000_000);
	}

	#[test]
	fn the_interval_follows_the_client() {
		let mut lock = PhaseLock::new();
		// A 59.94 Hz display with a 60 fps stream: the interval is its period.
		let on_time = Report::parse(&report(30, 16_683_350, 2_000_000, 0)).unwrap();
		assert_eq!(
			lock.update(&on_time, 60_000).unwrap().interval,
			Some(Duration::from_nanos(16_683_350))
		);
		// A 120 Hz display with a 60 fps stream: two refreshes.
		let mut lock = PhaseLock::new();
		let on_time = Report::parse(&report(60, 8_333_333, 2_000_000, 0)).unwrap();
		assert_eq!(
			lock.update(&on_time, 60_000).unwrap().interval,
			Some(Duration::from_nanos(16_666_666))
		);
		// A 50 fps stream on a 60 Hz display cannot keep one phase.
		let report = Report::parse(&report(30, 16_666_667, 1_000_000, 0)).unwrap();
		assert_eq!(PhaseLock::new().update(&report, 50_000), None);
	}

	#[test]
	fn a_steady_drift_becomes_a_trim() {
		// The host's clock runs 100 ppm slow against the client's (1.7 µs a frame at 60 Hz): the
		// lock must run the frames faster until the lead stays still.
		const DRIFT: f64 = 1_667.0;
		let mut lock = PhaseLock::new();
		let period = 16_666_667.0;
		let mut lead = 1_000_000.0;
		let mut interval = period;
		for _ in 0..200 {
			let body = report(30, period as u32, lead as i32, 0);
			let pacing = lock.update(&Report::parse(&body).unwrap(), 60_000).unwrap();
			interval = pacing.interval.unwrap().as_nanos() as f64;
			// Thirty frames at the new interval on the slow clock, then the shift.
			lead -= 30.0 * (interval + DRIFT - period) + pacing.shift_ns as f64;
		}
		assert!((lead - MARGIN_NS).abs() < 20_000.0, "lead {lead}");
		assert!((interval + DRIFT - period).abs() < 100.0, "interval {interval}");
	}
}
