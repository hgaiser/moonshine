//! The samples between PipeWire's graph and Moonshine's clock.
//!
//! The graph gives the sink's samples in its own quanta, and only while an application plays.
//! Moonshine's clock takes one tick of samples at a time, also during silence. The ring holds the
//! difference: it waits for one tick and one quantum before it gives samples, so that a quantum that
//! comes a little late does not cut the sound. When the graph stops, the ring empties, and each tick
//! gets silence.

use std::collections::VecDeque;

/// Interleaved samples, of one layout.
pub(super) struct SampleRing {
	samples: VecDeque<f32>,
	channels: usize,
	/// The frames the ring waits for, after it ran empty, before it gives samples again.
	prime_frames: usize,
	/// The most frames the ring holds. Older samples are dropped, so that the delay stays short.
	max_frames: usize,
	primed: bool,
}

impl SampleRing {
	pub fn new(channels: usize, prime_frames: usize, max_frames: usize) -> Self {
		Self {
			samples: VecDeque::with_capacity(max_frames * channels),
			channels,
			prime_frames,
			max_frames,
			primed: false,
		}
	}

	pub fn channels(&self) -> usize {
		self.channels
	}

	/// Start again with another layout, and drop the samples.
	pub fn reset(&mut self, channels: usize) {
		self.samples.clear();
		self.channels = channels;
		self.primed = false;
	}

	/// Change how many frames the ring waits for, and how many it holds.
	pub fn set_limits(&mut self, prime_frames: usize, max_frames: usize) {
		self.prime_frames = prime_frames;
		self.max_frames = max_frames;
	}

	pub fn push(&mut self, samples: &[f32]) {
		self.samples.extend(samples);
		let max = self.max_frames * self.channels;
		if self.samples.len() > max {
			// The consumer is slower, or it has not started: keep only the newest samples.
			let keep = self.prime_frames.min(self.max_frames) * self.channels;
			let drop = self.samples.len() - keep;
			self.samples.drain(..drop);
		}
	}

	/// Fill `out` with the next samples, or with silence. `out` holds whole frames.
	pub fn pop(&mut self, out: &mut [f32]) {
		if !self.primed {
			if self.samples.len() < self.prime_frames * self.channels {
				out.fill(0.0);
				return;
			}
			self.primed = true;
		}
		let take = out.len().min(self.samples.len());
		for (slot, sample) in out.iter_mut().zip(self.samples.drain(..take)) {
			*slot = sample;
		}
		if take < out.len() {
			// The graph stopped, or a quantum is late: wait again.
			out[take..].fill(0.0);
			self.primed = false;
		}
	}

	#[cfg(test)]
	fn len_frames(&self) -> usize {
		self.samples.len() / self.channels
	}
}

#[cfg(test)]
mod tests {
	use super::SampleRing;

	fn frames(count: usize, value: f32) -> Vec<f32> {
		vec![value; count * 2]
	}

	#[test]
	fn the_ring_gives_silence_until_it_is_primed() {
		let mut ring = SampleRing::new(2, 15, 100);
		let mut out = frames(10, 9.0);

		ring.push(&frames(10, 1.0));
		ring.pop(&mut out);
		assert!(out.iter().all(|&s| s == 0.0));

		ring.push(&frames(5, 1.0));
		ring.pop(&mut out);
		assert!(out.iter().all(|&s| s == 1.0));
		assert_eq!(ring.len_frames(), 5);
	}

	#[test]
	fn a_short_ring_fills_with_silence_and_waits_again() {
		let mut ring = SampleRing::new(2, 10, 100);
		ring.push(&frames(14, 1.0));
		let mut out = frames(10, 9.0);
		ring.pop(&mut out);

		ring.pop(&mut out);
		assert!(out[..8].iter().all(|&s| s == 1.0));
		assert!(out[8..].iter().all(|&s| s == 0.0));

		// Primed again only after ten more frames.
		ring.push(&frames(9, 1.0));
		ring.pop(&mut out);
		assert!(out.iter().all(|&s| s == 0.0));
	}

	#[test]
	fn a_full_ring_keeps_the_newest_samples() {
		let mut ring = SampleRing::new(2, 10, 30);
		ring.push(&frames(25, 1.0));
		ring.push(&frames(10, 2.0));
		assert_eq!(ring.len_frames(), 10);

		let mut out = frames(10, 9.0);
		ring.pop(&mut out);
		assert!(out.iter().all(|&s| s == 2.0));
	}

	#[test]
	fn a_reset_drops_the_samples_and_changes_the_layout() {
		let mut ring = SampleRing::new(2, 1, 30);
		ring.push(&frames(5, 1.0));
		ring.reset(6);
		assert_eq!(ring.channels(), 6);
		let mut out = vec![9.0; 6];
		ring.pop(&mut out);
		assert!(out.iter().all(|&s| s == 0.0));
	}
}
