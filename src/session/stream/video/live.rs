//! What changes in a client's video stream while it runs, shared by the stream's threads and its
//! control stream. What the client and the host agreed on is the
//! [`VideoStreamContext`](super::VideoStreamContext).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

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
	/// The pace of the packets after lost frames, in bits per second (see
	/// [`LossPace`](super::loss_pace::LossPace)). 0: none.
	loss_pace: AtomicU64,
	/// The least pace for the client's link, in bits per second, which the bitrate needs that the
	/// client set. 0: it set none.
	least_pace: AtomicU64,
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

	pub fn loss_pace(&self) -> Option<u64> {
		Some(self.loss_pace.load(Ordering::Relaxed)).filter(|&pace| pace > 0)
	}

	pub fn set_loss_pace(&self, pace: Option<u64>) {
		self.loss_pace.store(pace.unwrap_or(0), Ordering::Relaxed);
	}

	pub fn least_pace(&self) -> u64 {
		self.least_pace.load(Ordering::Relaxed)
	}

	pub fn set_least_pace(&self, pace: u64) {
		self.least_pace.store(pace, Ordering::Relaxed);
	}

	pub fn away(&self) -> bool {
		self.away.load(Ordering::Relaxed)
	}

	pub fn set_away(&self, away: bool) {
		self.away.store(away, Ordering::Relaxed);
	}
}
