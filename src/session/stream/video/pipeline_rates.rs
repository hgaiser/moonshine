//! The frame rates of the video pipeline's stages, for a client's statistics (control message
//! 0x553D, both ways).
//!
//! The client asks with version u8 (not 0), enabled u8 (0 or 1) and interval u16 in ms (500 to
//! 10000), little-endian. While enabled, the host sends a report every interval: version u8 (1),
//! flags u8 (bit 0: the window is shorter than the interval), reserved u16, window u32 in ms,
//! then five rates u32 in mHz over the window: frames the compositor made, frames the pipeline
//! took, new frames into the encoder, encoded frames sent, and frames encoded again without new
//! content.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Control message type of the request and the report.
pub const PIPELINE_RATES_MESSAGE: u16 = 0x553D;

/// The intervals a client may ask for.
const INTERVALS_MS: std::ops::RangeInclusive<u16> = 500..=10_000;

/// Frame counts of one stream's pipeline, from its start.
#[derive(Debug, Default)]
pub struct PipelineCounters {
	/// The compositor's sequence number of the newest frame the pipeline saw.
	composited: AtomicU64,
	captured: AtomicU64,
	submitted: AtomicU64,
	sent: AtomicU64,
	repeated: AtomicU64,
}

impl PipelineCounters {
	/// The pipeline took the compositor's frame `sequence`.
	pub fn captured(&self, sequence: u64) {
		self.composited.store(sequence, Ordering::Relaxed);
		self.captured.fetch_add(1, Ordering::Relaxed);
	}

	/// A new frame went into the encoder.
	pub fn submitted(&self) {
		self.submitted.fetch_add(1, Ordering::Relaxed);
	}

	/// The last frame went into the encoder again, without new content.
	pub fn repeated(&self) {
		self.repeated.fetch_add(1, Ordering::Relaxed);
	}

	/// An encoded frame went to the sender.
	pub fn sent(&self) {
		self.sent.fetch_add(1, Ordering::Relaxed);
	}

	fn counts(&self) -> [u64; 5] {
		[
			self.composited.load(Ordering::Relaxed),
			self.captured.load(Ordering::Relaxed),
			self.submitted.load(Ordering::Relaxed),
			self.sent.load(Ordering::Relaxed),
			self.repeated.load(Ordering::Relaxed),
		]
	}
}

/// A client's request: the interval of the reports, or `None` to stop them. `Err` for a
/// malformed request.
pub fn parse_request(body: &[u8]) -> Result<Option<Duration>, ()> {
	let [version, enabled, low, high, ..] = body else {
		return Err(());
	};
	let interval = u16::from_le_bytes([*low, *high]);
	match (version, enabled) {
		(0, _) => Err(()),
		(_, 0) => Ok(None),
		(_, 1) if INTERVALS_MS.contains(&interval) => Ok(Some(Duration::from_millis(interval.into()))),
		_ => Err(()),
	}
}

/// The reports to one client.
pub struct RateReports {
	interval: Duration,
	/// The counts at the start of the window.
	since: (Instant, [u64; 5]),
}

impl RateReports {
	pub fn new(interval: Duration, counters: &PipelineCounters, now: Instant) -> Self {
		Self {
			interval,
			since: (now, counters.counts()),
		}
	}

	/// The report that is due now, if one is.
	pub fn poll(&mut self, counters: &PipelineCounters, now: Instant) -> Option<[u8; 28]> {
		let window = now.saturating_duration_since(self.since.0);
		if window < self.interval {
			return None;
		}
		let counts = counters.counts();
		let report = report(window, &self.since.1, &counts);
		self.since = (now, counts);
		Some(report)
	}
}

fn report(window: Duration, before: &[u64; 5], after: &[u64; 5]) -> [u8; 28] {
	let window_ms = u32::try_from(window.as_millis()).unwrap_or(u32::MAX).max(1);
	let mut report = [0; 28];
	report[0] = 1;
	// The flags stay 0: a report goes only after a whole interval.
	report[4..8].copy_from_slice(&window_ms.to_le_bytes());
	for (index, (before, after)) in before.iter().zip(after).enumerate() {
		let frames = after.saturating_sub(*before);
		let millihertz = frames.saturating_mul(1_000_000) / u64::from(window_ms);
		let millihertz = u32::try_from(millihertz).unwrap_or(u32::MAX - 1);
		report[8 + index * 4..12 + index * 4].copy_from_slice(&millihertz.to_le_bytes());
	}
	report
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn requests_parse() {
		assert_eq!(parse_request(&[1, 1, 0xE8, 0x03]), Ok(Some(Duration::from_secs(1))));
		assert_eq!(parse_request(&[1, 0, 0, 0]), Ok(None));
		assert_eq!(parse_request(&[1, 1, 100, 0]), Err(()));
		assert_eq!(parse_request(&[0, 1, 0xE8, 0x03]), Err(()));
		assert_eq!(parse_request(&[1, 2, 0xE8, 0x03]), Err(()));
		assert_eq!(parse_request(&[1, 1, 0xE8]), Err(()));
	}

	#[test]
	fn reports_give_the_rate_of_each_stage() {
		let counters = PipelineCounters::default();
		let start = Instant::now();
		let mut reports = RateReports::new(Duration::from_secs(1), &counters, start);
		assert_eq!(reports.poll(&counters, start + Duration::from_millis(500)), None);
		for sequence in 1..=60 {
			counters.captured(sequence * 2);
			counters.submitted();
			counters.sent();
		}
		counters.repeated();
		let report = reports
			.poll(&counters, start + Duration::from_secs(1))
			.expect("a report");
		let field = |at: usize| u32::from_le_bytes(report[at..at + 4].try_into().unwrap());
		assert_eq!((report[0], report[1]), (1, 0));
		assert_eq!(field(4), 1000);
		assert_eq!(field(8), 120_000, "the compositor made 120 frames");
		assert_eq!(field(12), 60_000);
		assert_eq!(field(16), 60_000);
		assert_eq!(field(20), 60_000);
		assert_eq!(field(24), 1000);
		// The next window starts at this report.
		assert_eq!(reports.poll(&counters, start + Duration::from_millis(1500)), None);
	}
}
