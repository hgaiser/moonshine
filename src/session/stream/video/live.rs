//! What changes in a client's video stream while it runs, shared by the stream's threads and its
//! control stream. What the client and the host agreed on is the
//! [`VideoStreamContext`](super::VideoStreamContext).

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::host_timing::HostTiming;
use super::pipeline_rates::PipelineCounters;

#[derive(Default)]
pub(crate) struct LiveVideo {
	/// Frame counts of the pipeline's stages, for the client's statistics.
	pub counters: PipelineCounters,
	/// The times of the stream's pictures on the host.
	pub timing: HostTiming,
	/// The stream's share of video FEC, in percent of the data.
	fec_percent: AtomicU8,
	/// Whether the client is away: its encoder skips the captures until it is back, and then
	/// starts again with a key frame.
	away: AtomicBool,
}

impl LiveVideo {
	pub fn new(fec_percent: u8) -> Self {
		Self {
			fec_percent: AtomicU8::new(fec_percent),
			..Default::default()
		}
	}

	pub fn fec_percentage(&self) -> u8 {
		self.fec_percent.load(Ordering::Relaxed)
	}

	pub fn set_fec_percentage(&self, percent: u8) {
		self.fec_percent.store(percent, Ordering::Relaxed);
	}

	pub fn away(&self) -> bool {
		self.away.load(Ordering::Relaxed)
	}

	pub fn set_away(&self, away: bool) {
		self.away.store(away, Ordering::Relaxed);
	}
}
