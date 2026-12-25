//! The video FEC that a client picks: the launch parameter `rlFecPercentage` and the client's
//! loss reports (control message 0x5539, client to host, about once a second).
//!
//! With `auto`, the reports set the share of parity: it goes up at once when the loss grows,
//! and down slowly when the link stays clean. A fixed share replaces the host's. PyroWave keeps
//! the host's share under `auto`, as the protocol says.
//!
//! A report, little-endian: version u8 (not 0), flags u8, reserved u16, sequence u32, data
//! shards u32, parity shards u32 and missing shards u32 of the FEC blocks that finished in the
//! interval, blocks that could not be recovered u16, the interval u16 in ms (250 to 5000).

use std::time::{Duration, Instant};

/// Control message type of a client's FEC report.
pub const FEC_REPORT_MESSAGE: u16 = 0x5539;

/// The most parity a client gets, in percent of the data.
const MAX_PERCENT: u8 = 50;

/// The least parity under `auto`: a clean link keeps a little for single losses.
const MIN_AUTO_PERCENT: u8 = 5;

/// How long the share stays before it goes down.
const HOLD: Duration = Duration::from_secs(5);

/// The share of parity a client asked for at launch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FecChoice {
	/// The host's setting.
	#[default]
	Host,
	/// From the client's loss reports.
	Auto,
	/// A fixed share, in percent of the data.
	Fixed(u8),
}

impl FecChoice {
	/// The share used for both the launch bitrate and the first packets. Auto starts at the host's share.
	pub(crate) fn launch_percent(self, host: u8) -> u8 {
		match self {
			Self::Fixed(percent) => percent,
			Self::Host | Self::Auto => host,
		}
	}

	/// The choice of a `rlFecPercentage` value: `host`, `auto` or a number. `None` for anything
	/// else.
	pub fn parse(value: &str) -> Option<Self> {
		match value {
			"host" => Some(Self::Host),
			"auto" => Some(Self::Auto),
			_ if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
				Some(Self::Fixed(value.parse::<u8>().ok()?.min(MAX_PERCENT)))
			},
			_ => None,
		}
	}
}

/// One interval of the client's FEC results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FecReport {
	pub data_shards: u32,
	pub parity_shards: u32,
	pub missing_shards: u32,
	pub unrecovered_blocks: u16,
}

impl FecReport {
	/// Parses a report. More missing shards than shards and an interval outside 250 to 5000 ms
	/// make it invalid.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 24 || body[0] == 0 {
			return None;
		}
		let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().expect("four bytes"));
		let report = Self {
			data_shards: word(8),
			parity_shards: word(12),
			missing_shards: word(16),
			unrecovered_blocks: u16::from_le_bytes([body[20], body[21]]),
		};
		let interval_ms = u16::from_le_bytes([body[22], body[23]]);
		let shards = u64::from(report.data_shards) + u64::from(report.parity_shards);
		(u64::from(report.missing_shards) <= shards && (250..=5000).contains(&interval_ms)).then_some(report)
	}

	/// The share of the shards that did not arrive, or `None` without shards.
	pub(crate) fn loss(&self) -> Option<f64> {
		let shards = u64::from(self.data_shards) + u64::from(self.parity_shards);
		(shards > 0).then(|| f64::from(self.missing_shards) / shards as f64)
	}
}

/// Picks the share of parity from the client's reports.
pub struct AutoFec {
	percent: u8,
	/// The loss, smoothed over the reports.
	loss: f64,
	/// When the share last changed.
	changed: Instant,
}

impl AutoFec {
	pub fn new(percent: u8, now: Instant) -> Self {
		Self {
			percent,
			loss: 0.0,
			changed: now,
		}
	}

	/// Takes a report: the new share, when it changes.
	pub fn update(&mut self, report: &FecReport, now: Instant) -> Option<u8> {
		let loss = report.loss()?;
		// Up fast, down slow: one bad interval counts at once.
		self.loss = if loss > self.loss {
			loss
		} else {
			0.7 * self.loss + 0.3 * loss
		};
		// Reed-Solomon recovers up to its parity, and losses come in bursts: three times the
		// loss, and two points more. The small margin keeps 15.000001 at 15.
		let mut target = (self.loss * 300.0 + 2.0 - 1e-6)
			.ceil()
			.clamp(f64::from(MIN_AUTO_PERCENT), f64::from(MAX_PERCENT)) as u8;
		if report.unrecovered_blocks > 0 {
			// Blocks were lost even so: more than the loss alone asks for.
			target = target.max(self.percent.saturating_add(10)).min(MAX_PERCENT);
		}
		let change = if target > self.percent {
			true
		} else {
			// Down only after a quiet hold, and not for a small step.
			target + 2 <= self.percent && now.saturating_duration_since(self.changed) >= HOLD
		};
		if !change {
			return None;
		}
		self.percent = target;
		self.changed = now;
		Some(target)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn report(data: u32, parity: u32, missing: u32, unrecovered: u16) -> Vec<u8> {
		let mut body = vec![1, 0, 0, 0];
		body.extend_from_slice(&7u32.to_le_bytes());
		body.extend_from_slice(&data.to_le_bytes());
		body.extend_from_slice(&parity.to_le_bytes());
		body.extend_from_slice(&missing.to_le_bytes());
		body.extend_from_slice(&unrecovered.to_le_bytes());
		body.extend_from_slice(&1000u16.to_le_bytes());
		body
	}

	#[test]
	fn choices_parse() {
		assert_eq!(FecChoice::parse("host"), Some(FecChoice::Host));
		assert_eq!(FecChoice::parse("auto"), Some(FecChoice::Auto));
		assert_eq!(FecChoice::parse("15"), Some(FecChoice::Fixed(15)));
		assert_eq!(
			FecChoice::parse("90"),
			Some(FecChoice::Fixed(50)),
			"the share is capped"
		);
		assert_eq!(FecChoice::parse("300"), None);
		assert_eq!(FecChoice::parse("-1"), None);
		assert_eq!(FecChoice::parse(""), None);
	}

	#[test]
	fn reports_parse() {
		let parsed = FecReport::parse(&report(1000, 200, 30, 1)).expect("a report");
		assert_eq!(
			parsed,
			FecReport {
				data_shards: 1000,
				parity_shards: 200,
				missing_shards: 30,
				unrecovered_blocks: 1
			}
		);
		assert_eq!(FecReport::parse(&report(10, 0, 11, 0)), None, "more missing than sent");
		let mut short_interval = report(10, 0, 0, 0);
		short_interval[22..24].copy_from_slice(&100u16.to_le_bytes());
		assert_eq!(FecReport::parse(&short_interval), None);
		assert_eq!(FecReport::parse(&report(10, 0, 0, 0)[..20]), None);
	}

	#[test]
	fn loss_raises_the_share_at_once_and_it_falls_slowly() {
		let start = Instant::now();
		let mut fec = AutoFec::new(20, start);
		let clean = FecReport::parse(&report(1000, 100, 0, 0)).unwrap();
		// A clean link does not lower the share before the hold.
		assert_eq!(fec.update(&clean, start + Duration::from_secs(1)), None);
		assert_eq!(fec.update(&clean, start + HOLD), Some(MIN_AUTO_PERCENT));
		// 5% loss: 3 × 5 + 2 = 17%, at once.
		let lossy = FecReport::parse(&report(950, 50, 50, 0)).unwrap();
		assert_eq!(fec.update(&lossy, start + HOLD + Duration::from_secs(1)), Some(17));
		// Unrecovered blocks add ten points.
		let failing = FecReport::parse(&report(950, 50, 50, 2)).unwrap();
		assert_eq!(fec.update(&failing, start + HOLD + Duration::from_secs(2)), Some(27));
		// Heavy loss stops at the cap.
		let heavy = FecReport::parse(&report(600, 400, 400, 5)).unwrap();
		assert_eq!(
			fec.update(&heavy, start + HOLD + Duration::from_secs(3)),
			Some(MAX_PERCENT)
		);
	}
}
