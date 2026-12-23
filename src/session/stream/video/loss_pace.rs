//! Slows the video packets down for a client that loses frames.
//!
//! A frame leaves in one burst, at the speed of the host's link. On a slow port or adapter in
//! front of the client, the burst can overflow a small buffer, although the bitrate is well below
//! what the link carries. The client cannot tell that its link is slow, but it tells which frames
//! it lost: Moonlight sends the state of each frame's FEC block that missed packets (control
//! message 0x5502). When it loses several frames in a short time, the packets of each frame are
//! spread over most of the frame's time, until the link has been clean for a while.
//!
//! A report, big-endian: frame u32, highest sequence number u16, next sequence number u16,
//! missing packets u16, data packets u16, parity packets u16, received data packets u16, received
//! parity packets u16, FEC percentage u8, block u8, blocks u8.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Control message type of a client's report of a FEC block that missed packets.
pub const FEC_STATUS_MESSAGE: u16 = 0x5502;

/// This many lost frames...
const FRAMES: usize = 3;
/// ...within this time slow the packets down.
const WITHIN: Duration = Duration::from_secs(2);
/// After this time without a lost frame, the packets go as fast as before. Only once: when the
/// frames get lost again then, the link needs the pace.
const CLEAN: Duration = Duration::from_secs(30);
/// The pace, as a share of the stream's bitrate.
const ABOVE_BITRATE: f64 = 1.5;

/// Whether the packets of a client's stream are slowed down.
#[derive(Default)]
pub(crate) struct LossPace {
	/// When the last frames were lost, the newest last.
	lost: VecDeque<Instant>,
	/// The last lost frame. A frame of several FEC blocks can have several reports.
	last_frame: Option<u32>,
	active: bool,
	lifted: bool,
}

impl LossPace {
	/// Take a report. `None` when it is not valid.
	pub fn report(&mut self, body: &[u8], now: Instant) -> Option<()> {
		let body: &[u8; 21] = body.try_into().ok()?;
		let short = |at: usize| u32::from(u16::from_be_bytes([body[at], body[at + 1]]));
		let frame = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
		let (data, received) = (short(10), short(14) + short(16));
		// The client also reports a block that it could repair.
		if received >= data || self.last_frame == Some(frame) {
			return Some(());
		}
		self.last_frame = Some(frame);
		self.lost.push_back(now);
		if self.lost.len() > FRAMES {
			self.lost.pop_front();
		}
		if !self.active && self.lost.len() == FRAMES && now - self.lost[0] <= WITHIN {
			self.active = true;
			tracing::info!("The client loses frames: sending the video packets more slowly.");
		}
		Some(())
	}

	/// The pace now, in bits per second, for a stream of `kbps`. `None`: as fast as they go.
	pub fn pace(&mut self, kbps: u32, now: Instant) -> Option<u64> {
		if self.active && !self.lifted && self.lost.back().is_some_and(|&last| now - last >= CLEAN) {
			tracing::info!("The client lost no more frames: sending the video packets at full speed again.");
			self.active = false;
			self.lifted = true;
		}
		self.active.then_some((f64::from(kbps) * 1000.0 * ABOVE_BITRATE) as u64)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A report as Moonlight sends it, of a block with 100 data and 20 parity packets.
	fn report(frame: u32, received_data: u16, received_parity: u16) -> Vec<u8> {
		let mut body = frame.to_be_bytes().to_vec();
		for value in [900, 850, 30, 100, 20, received_data, received_parity] {
			body.extend_from_slice(&u16::to_be_bytes(value));
		}
		body.extend_from_slice(&[20, 0, 1]);
		body
	}

	fn lose(pace: &mut LossPace, first: u32, now: Instant) {
		for frame in first..first + 3 {
			pace.report(&report(frame, 60, 10), now).unwrap();
		}
	}

	#[test]
	fn several_lost_frames_slow_the_packets_down() {
		let now = Instant::now();
		let mut pace = LossPace::default();
		// Repaired, and two blocks of one frame.
		for body in [report(1, 90, 15), report(2, 90, 10), report(3, 60, 0), report(3, 50, 0)] {
			pace.report(&body, now).unwrap();
		}
		pace.report(&report(4, 60, 0), now).unwrap();
		assert_eq!(pace.pace(40_000, now), None);
		// The third one, too late and then in time.
		pace.report(&report(5, 60, 0), now + Duration::from_secs(3)).unwrap();
		assert_eq!(pace.pace(40_000, now + Duration::from_secs(3)), None);
		pace.report(&report(6, 60, 0), now + Duration::from_secs(3)).unwrap();
		pace.report(&report(7, 60, 0), now + Duration::from_secs(4)).unwrap();
		assert_eq!(pace.pace(40_000, now + Duration::from_secs(4)), Some(60_000_000));

		assert_eq!(pace.report(&report(8, 0, 0)[..20], now), None);
	}

	#[test]
	fn the_pace_lifts_once() {
		let start = Instant::now();
		let mut pace = LossPace::default();
		lose(&mut pace, 1, start);
		assert!(pace.pace(1000, start + Duration::from_secs(29)).is_some());
		assert!(pace.pace(1000, start + Duration::from_secs(30)).is_none());
		let again = start + Duration::from_secs(40);
		lose(&mut pace, 10, again);
		assert!(pace.pace(1000, again + Duration::from_secs(3600)).is_some());
	}
}
