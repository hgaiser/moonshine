//! Closed-loop CBR: trims the encoder's bitrate so that its P-frames average what they should.
//!
//! A hardware encoder's CBR can overshoot its target, and a link with no headroom above the
//! stream's bitrate (a USB Ethernet adapter, say) then drops packets. With `rate_control = "cbr"`
//! the packet consumer compares the P-frames of about two seconds with the budget that each was
//! encoded for. Outside a ±2.5% deadband, the trim moves by `(1 / ratio) ^ 0.6`, kept between 75%
//! and 100%. The encoder takes the trimmed bitrate mid-stream, without a key frame. Key frames are
//! left out: they are rare and large, and paid for by the VBV, not the average.
//!
//! The budget comes with each frame, because it changes while the stream runs: the rate controller
//! and the client change the bitrate, and [`super::content_rate`] the frame rate it is spread over.

/// How much stream time a measurement covers, in seconds.
const WINDOW_SECONDS: f64 = 2.0;
/// The deadband around the budget, as a fraction of it.
const DEADBAND: f64 = 0.025;
/// How much of the measured error one step corrects, as an exponent of the ratio.
const GAIN: f64 = 0.6;
/// The lowest trim.
const FLOOR: f64 = 0.75;

/// What a frame should take: a share of the stream's bitrate, before the trim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameBudget {
	/// The bitrate, in bits per second.
	pub bps: u32,
	/// The frame rate it is spread over, in mHz.
	pub fps_millihz: u32,
}

/// A new trim for the encoder, and what it was decided from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Correction {
	/// The share of its bitrate to give the encoder.
	pub trim: f64,
	/// The trim before.
	pub previous: f64,
	/// What the frames took, as a share of their budgets.
	pub ratio: f64,
}

/// `bps` with a trim.
pub(super) fn trimmed(bps: u32, trim: f64) -> u32 {
	(f64::from(bps) * trim).round() as u32
}

/// Measures the encoded frames and decides the trim.
pub(super) struct BitrateTrim {
	trim: f64,
	/// The stream time of the frames measured so far.
	seconds: f64,
	bits: f64,
	budget_bits: f64,
}

impl BitrateTrim {
	pub fn new() -> Self {
		Self {
			trim: 1.0,
			seconds: 0.0,
			bits: 0.0,
			budget_bits: 0.0,
		}
	}

	/// Count an encoded frame. At the end of a measurement, gives the new trim if it changes.
	///
	/// Each frame is compared with its own budget, not with wall time, so captures that did not come
	/// (a static screen) do not count as an undershoot.
	pub fn record(&mut self, encoded_bytes: usize, key_frame: bool, budget: FrameBudget) -> Option<Correction> {
		if key_frame || budget.bps == 0 || budget.fps_millihz == 0 {
			return None;
		}
		let interval = 1000.0 / f64::from(budget.fps_millihz);
		self.seconds += interval;
		self.bits += encoded_bytes as f64 * 8.0;
		self.budget_bits += f64::from(budget.bps) * interval;
		// Half a frame of slack, as the intervals do not add up exactly.
		if self.seconds + interval / 2.0 < WINDOW_SECONDS {
			return None;
		}
		let ratio = self.bits / self.budget_bits;
		(self.seconds, self.bits, self.budget_bits) = (0.0, 0.0, 0.0);
		if ratio <= 0.0 || (ratio - 1.0).abs() <= DEADBAND {
			return None;
		}
		let previous = self.trim;
		self.trim = (previous * (1.0 / ratio).powf(GAIN)).clamp(FLOOR, 1.0);
		(self.trim != previous).then_some(Correction {
			trim: self.trim,
			previous,
			ratio,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const BUDGET: FrameBudget = FrameBudget {
		bps: 200_000_000,
		fps_millihz: 120_000,
	};

	/// The bytes of a frame that takes `ratio` of its budget.
	fn bytes(ratio: f64, budget: FrameBudget) -> usize {
		(ratio * f64::from(budget.bps) / 8.0 * 1000.0 / f64::from(budget.fps_millihz)) as usize
	}

	/// The correction after two seconds of P-frames that take `ratio` of their budget.
	fn window(trim: &mut BitrateTrim, ratio: f64, budget: FrameBudget) -> Option<Correction> {
		(0..budget.fps_millihz / 500)
			.filter_map(|_| trim.record(bytes(ratio, budget), false, budget))
			.last()
	}

	#[test]
	fn a_measurement_takes_two_seconds_of_frames() {
		for fps_millihz in [24_000, 59_940, 60_000, 119_880, 120_000, 144_000] {
			let budget = FrameBudget { fps_millihz, ..BUDGET };
			let mut trim = BitrateTrim::new();
			let frames = (1..=1000)
				.find(|_| trim.record(bytes(1.5, budget), false, budget).is_some())
				.unwrap();
			assert_eq!(
				frames,
				(f64::from(fps_millihz) / 500.0).round() as u32,
				"{fps_millihz} mHz"
			);
		}
	}

	#[test]
	fn inside_the_deadband_nothing_changes() {
		let mut trim = BitrateTrim::new();
		for ratio in [1.0, 1.024, 0.976] {
			assert_eq!(window(&mut trim, ratio, BUDGET), None, "{ratio}");
		}
		assert!(window(&mut trim, 1.026, BUDGET).is_some());
	}

	#[test]
	fn an_overshoot_lowers_the_trim() {
		let correction = window(&mut BitrateTrim::new(), 1.1, BUDGET).unwrap();
		assert_eq!(correction.previous, 1.0);
		assert!((correction.ratio - 1.1).abs() < 1e-4, "{correction:?}");
		assert!(
			(correction.trim - (1.0f64 / 1.1).powf(GAIN)).abs() < 1e-4,
			"{correction:?}"
		);
		assert_eq!(trimmed(200_000_000, 0.9), 180_000_000);
	}

	#[test]
	fn the_trim_stays_between_75_and_100_percent() {
		let mut trim = BitrateTrim::new();
		// The encoder never gets more than its bitrate.
		assert_eq!(window(&mut trim, 0.5, BUDGET), None);
		for _ in 0..20 {
			window(&mut trim, 2.0, BUDGET);
		}
		assert_eq!(trim.trim, FLOOR);
		for _ in 0..20 {
			window(&mut trim, 0.5, BUDGET);
		}
		assert_eq!(trim.trim, 1.0);
	}

	#[test]
	fn key_frames_and_empty_budgets_are_left_out() {
		let mut trim = BitrateTrim::new();
		for _ in 0..1000 {
			assert_eq!(trim.record(5_000_000, true, BUDGET), None);
			assert_eq!(trim.record(5_000_000, false, FrameBudget { bps: 0, ..BUDGET }), None);
			let no_rate = FrameBudget {
				fps_millihz: 0,
				..BUDGET
			};
			assert_eq!(trim.record(5_000_000, false, no_rate), None);
		}
		assert_eq!(window(&mut trim, 1.0, BUDGET), None);
	}

	#[test]
	fn frames_are_measured_against_the_budget_they_were_encoded_for() {
		// A game at half the stream's rate: each frame gets twice the bits, which is no overshoot.
		let half = FrameBudget {
			fps_millihz: 60_000,
			..BUDGET
		};
		let mut trim = BitrateTrim::new();
		assert_eq!(window(&mut trim, 1.0, half), None);
		// The bitrate halves in the middle of a measurement.
		let lower = FrameBudget {
			bps: BUDGET.bps / 2,
			..BUDGET
		};
		for budget in [BUDGET, lower] {
			for _ in 0..120 {
				assert_eq!(trim.record(bytes(1.0, budget), false, budget), None);
			}
		}
	}

	#[test]
	fn it_converges_on_an_encoder_that_overshoots_by_a_fixed_factor() {
		let mut trim = BitrateTrim::new();
		for _ in 0..30 {
			let ratio = trim.trim * 1.08;
			window(&mut trim, ratio, BUDGET);
		}
		let ratio = trim.trim * 1.08;
		assert!((ratio - 1.0).abs() <= DEADBAND, "{ratio}");
	}
}
