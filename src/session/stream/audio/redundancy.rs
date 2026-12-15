//! Repeated audio packets for clients that take them as recovery (`x-rl-audio.redundancy:1`).
//!
//! A repeat is the same datagram sent again: same sequence number, timestamp and (encrypted)
//! payload, so the client's audio queue drops whichever copy comes second. It goes out a few
//! milliseconds after the original, together with a later packet, so a short loss does not take
//! both copies. The client gives up on a missing packet about four packets and 10 ms after its
//! FEC block began, so the delay stays well inside that.
//!
//! The client reports no audio loss. Audio and video share the path, so the host repeats while
//! the client's video reports (packet arrivals, 0x5547, and FEC results, 0x5539) showed loss in
//! the last [`HOLD`], and only when one more copy of each audio packet fits in [`REPEAT_SHARE`]
//! of the client's bitrate. The audio FEC (two parity packets for four) stays as it is.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A report with at least this share of packets lost counts as loss.
const LOSS_THRESHOLD: f64 = 0.01;

/// How long after the last loss the host keeps repeating.
const HOLD: Duration = Duration::from_secs(5);

/// The delay of a repeat after its original, about.
const REPEAT_DELAY_US: u32 = 5_000;

/// The repeats may take at most this share of the client's bitrate (1 / 10).
const REPEAT_SHARE: u64 = 10;

/// Size of the RTP header.
const RTP_HEADER_SIZE: u64 = 12;

/// When the client last reported loss, shared by its control stream and the audio sender.
pub(crate) struct PathLoss {
	epoch: Instant,
	/// Milliseconds since `epoch` of the last loss, plus one; 0 for none.
	last_loss: AtomicU64,
}

impl Default for PathLoss {
	fn default() -> Self {
		Self {
			epoch: Instant::now(),
			last_loss: AtomicU64::new(0),
		}
	}
}

impl PathLoss {
	/// A client report: `lost` is the share of its packets that did not arrive.
	pub fn report(&self, lost: f64) {
		self.report_at(lost, Instant::now());
	}

	fn report_at(&self, lost: f64, now: Instant) {
		if lost >= LOSS_THRESHOLD {
			let ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
			self.last_loss.store(ms + 1, Ordering::Relaxed);
		}
	}

	/// Whether the client reported loss in the last [`HOLD`].
	pub fn recent(&self, now: Instant) -> bool {
		match self.last_loss.load(Ordering::Relaxed) {
			0 => false,
			at => {
				let since = now.saturating_duration_since(self.epoch).as_millis() as u64;
				since.saturating_sub(at - 1) < HOLD.as_millis() as u64
			},
		}
	}
}

/// Bits per second that one copy of each audio data packet takes on the wire: the RTP header and
/// the payload, which AES-CBC pads to whole blocks (at least one byte).
pub(crate) fn wire_bps(payload_bytes: usize, packet_us: u32, encrypted: bool) -> u64 {
	let payload = payload_bytes as u64;
	let payload = if encrypted { (payload / 16 + 1) * 16 } else { payload };
	(RTP_HEADER_SIZE + payload) * 8 * 1_000_000 / u64::from(packet_us.max(1))
}

/// Whether repeats of `repeat_bps` fit in the client's bitrate.
pub(crate) fn repeats_fit(repeat_bps: u64, client_kbps: u32) -> bool {
	repeat_bps * REPEAT_SHARE <= u64::from(client_kbps) * 1000
}

/// How many packets later a repeat goes out, for packets of `packet_us`.
pub(crate) fn repeat_distance(packet_us: u32) -> usize {
	REPEAT_DELAY_US.div_ceil(packet_us.max(1)).max(1) as usize
}

/// Keeps the last data packets sent, and gives back the one to send again.
pub(crate) struct Repeater {
	/// Packets between an original and its repeat.
	distance: usize,
	recent: VecDeque<Vec<u8>>,
	/// Whether the last packet was repeated, for the log.
	repeating: bool,
	/// Repeats sent.
	pub repeats: u64,
}

impl Repeater {
	pub fn new(distance: usize) -> Self {
		Self {
			distance,
			recent: VecDeque::with_capacity(distance + 1),
			repeating: false,
			repeats: 0,
		}
	}

	/// A data packet went out. Returns the packet sent `distance` packets before it when `repeat`
	/// (the path loses packets), to send again now.
	pub fn sent(&mut self, datagram: Vec<u8>, repeat: bool) -> Option<Vec<u8>> {
		if repeat != self.repeating {
			self.repeating = repeat;
			match repeat {
				true => tracing::info!("The client reports loss: sending each audio packet twice."),
				false => tracing::info!(
					"No loss for {} s: audio packets go out once ({} repeats).",
					HOLD.as_secs(),
					self.repeats
				),
			}
		}
		self.recent.push_back(datagram);
		if self.recent.len() <= self.distance {
			return None;
		}
		let oldest = self.recent.pop_front()?;
		if repeat {
			self.repeats += 1;
			Some(oldest)
		} else {
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn loss_turns_repeats_on_for_a_while() {
		let loss = PathLoss::default();
		let start = loss.epoch;
		assert!(!loss.recent(start));
		// Less than 1% is not loss.
		loss.report_at(0.005, start);
		assert!(!loss.recent(start));
		loss.report_at(0.05, start + Duration::from_secs(1));
		assert!(loss.recent(start + Duration::from_secs(1)));
		assert!(loss.recent(start + Duration::from_millis(5_999)));
		assert!(!loss.recent(start + Duration::from_secs(6)));
		// A clean report does not end it early; new loss extends it.
		loss.report_at(0.0, start + Duration::from_secs(2));
		assert!(loss.recent(start + Duration::from_secs(5)));
		loss.report_at(0.2, start + Duration::from_secs(5));
		assert!(loss.recent(start + Duration::from_secs(9)));
		// Loss at the epoch itself counts.
		let fresh = PathLoss::default();
		fresh.report_at(1.0, fresh.epoch);
		assert!(fresh.recent(fresh.epoch));
	}

	#[test]
	fn repeats_follow_their_originals() {
		let mut repeater = Repeater::new(2);
		let packet = |n: u8| vec![n; 4];
		assert_eq!(repeater.sent(packet(0), true), None);
		assert_eq!(repeater.sent(packet(1), true), None);
		assert_eq!(repeater.sent(packet(2), true), Some(packet(0)));
		assert_eq!(repeater.sent(packet(3), false), None);
		assert_eq!(repeater.sent(packet(4), true), Some(packet(2)));
		assert_eq!(repeater.sent(packet(5), true), Some(packet(3)));
		assert_eq!(repeater.repeats, 3);
	}

	#[test]
	fn repeats_go_out_about_5_ms_later() {
		// Opus and stereo PCM: the next packet. 5.1 PCM (2 ms): 3 packets. 7.1 PCM (1 ms): 5.
		assert_eq!(repeat_distance(5_000), 1);
		assert_eq!(repeat_distance(10_000), 1);
		assert_eq!(repeat_distance(6_250), 1);
		assert_eq!(repeat_distance(2_000), 3);
		assert_eq!(repeat_distance(1_000), 5);
		assert_eq!(repeat_distance(0), 5_000);
	}

	#[test]
	fn repeats_must_fit_the_bitrate() {
		// Stereo PCM, 960 bytes every 5 ms, encrypted: 976 + 12 bytes, 1.58 Mb/s.
		let pcm = wire_bps(960, 5_000, true);
		assert_eq!(pcm, 1_580_800);
		assert_eq!(wire_bps(960, 5_000, false), 1_555_200);
		assert!(!repeats_fit(pcm, 15_000));
		assert!(repeats_fit(pcm, 16_000));
		// High quality stereo Opus (320 bytes every 5 ms) fits from about 5.4 Mb/s.
		let opus = wire_bps(320, 5_000, true);
		assert!(!repeats_fit(opus, 5_000));
		assert!(repeats_fit(opus, 6_000));
	}
}
