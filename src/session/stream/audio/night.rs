//! Night mode: a compressor on a client's own stream, so quiet sounds (speech) come up and loud
//! ones (explosions) go down, for listening at a low volume.
//!
//! The level is the loudest channel's, followed fast as it rises and slowly as it falls. Above
//! [`THRESHOLD_DB`] the gain goes down by [`RATIO`]; [`MAKEUP_DB`] then brings everything up, and
//! a limiter keeps the peaks under [`CEILING`]. The gain moves smoothly, sample by sample.

use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Where the compression starts.
const THRESHOLD_DB: f32 = -30.0;
/// How much the level above the threshold is reduced.
const RATIO: f32 = 4.0;
/// The gain after compression.
const MAKEUP_DB: f32 = 12.0;
/// The highest peak.
const CEILING: f32 = 0.89;
/// The level follows a rise in this many seconds, and a fall in [`RELEASE_S`].
const ATTACK_S: f32 = 0.005;
const RELEASE_S: f32 = 0.25;
/// The stream's sample rate.
const RATE: f32 = 48_000.0;

/// A client's night mode: the switch, and the compressor's state.
pub(crate) struct NightMode {
	on: Arc<super::StreamAudio>,
	envelope: f32,
	attack: f32,
	release: f32,
}

impl NightMode {
	pub fn new(on: Arc<super::StreamAudio>) -> Self {
		Self {
			on,
			envelope: 0.0,
			attack: (-1.0 / (ATTACK_S * RATE)).exp(),
			release: (-1.0 / (RELEASE_S * RATE)).exp(),
		}
	}

	/// Compress interleaved samples in `channels` channels, while the switch is on.
	pub fn process(&mut self, buf: &mut [f32], channels: usize) {
		if !self.on.night.load(Ordering::Relaxed) {
			self.envelope = 0.0;
			return;
		}
		let makeup = db_to_gain(MAKEUP_DB);
		for frame in buf.chunks_exact_mut(channels.max(1)) {
			let peak = frame.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
			let coefficient = if peak > self.envelope {
				self.attack
			} else {
				self.release
			};
			self.envelope = peak + coefficient * (self.envelope - peak);
			let level_db = gain_to_db(self.envelope);
			let reduction_db = if level_db > THRESHOLD_DB {
				(level_db - THRESHOLD_DB) * (1.0 - 1.0 / RATIO)
			} else {
				0.0
			};
			let gain = db_to_gain(-reduction_db) * makeup;
			for sample in frame.iter_mut() {
				*sample = limit(*sample * gain);
			}
		}
	}
}

fn db_to_gain(db: f32) -> f32 {
	10f32.powf(db / 20.0)
}

fn gain_to_db(gain: f32) -> f32 {
	20.0 * gain.max(1e-9).log10()
}

/// A soft limit: unchanged below the knee, and never above [`CEILING`].
fn limit(sample: f32) -> f32 {
	let knee = CEILING * 0.8;
	let magnitude = sample.abs();
	if magnitude <= knee {
		return sample;
	}
	let over = magnitude - knee;
	let room = CEILING - knee;
	(knee + room * (over / room).tanh()).copysign(sample)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::StreamAudio;

	fn tone(amplitude: f32, frames: usize) -> Vec<f32> {
		(0..frames)
			.flat_map(|n| {
				let sample = amplitude * (n as f32 * 2.0 * std::f32::consts::PI * 440.0 / RATE).sin();
				[sample, sample]
			})
			.collect()
	}

	fn peak(buf: &[f32]) -> f32 {
		buf.iter().fold(0f32, |peak, sample| peak.max(sample.abs()))
	}

	/// The peak of the last half second of a second of tone at `amplitude`.
	fn settled_peak(amplitude: f32) -> f32 {
		let mut night = NightMode::new(Arc::new(StreamAudio::stereo(true)));
		let mut buf = tone(amplitude, RATE as usize);
		night.process(&mut buf, 2);
		peak(&buf[buf.len() / 2..])
	}

	#[test]
	fn quiet_sounds_come_up_and_loud_ones_go_down() {
		let quiet = settled_peak(0.01);
		let loud = settled_peak(0.9);
		assert!(quiet > 0.03, "{quiet}");
		assert!(loud <= CEILING, "{loud}");
		// The 39 dB between them shrink to much less.
		let range_db = gain_to_db(loud) - gain_to_db(quiet);
		assert!(range_db < 25.0, "{range_db}");
	}

	#[test]
	fn nothing_changes_while_it_is_off() {
		let on = Arc::new(StreamAudio::stereo(false));
		let mut night = NightMode::new(on.clone());
		let mut buf = tone(0.5, 4800);
		let before = buf.clone();
		night.process(&mut buf, 2);
		assert_eq!(buf, before);
		on.night.store(true, Ordering::Relaxed);
		night.process(&mut buf, 2);
		assert_ne!(buf, before);
	}

	#[test]
	fn the_limit_holds_peaks_under_the_ceiling() {
		assert_eq!(limit(0.1), 0.1);
		assert!(limit(5.0) <= CEILING);
		assert!(limit(-5.0) >= -CEILING);
		assert!(limit(0.8) > limit(0.75));
	}
}
