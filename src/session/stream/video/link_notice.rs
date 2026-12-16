//! Link notices (control message 0x5538): the host tells a client that asked when it holds the
//! video bitrate below the client's for the network, so the client can say why its picture got
//! softer.
//!
//! The client sends a request (version u8 = 1, flags u8 with bit 0 = enabled, reserved u16). The
//! host then sends a notice on each change, at most once each second, the newest when changes
//! come faster: version u8 (1), state u8 (0 full, 1 limited, 2 floor), reason u8 (0 none,
//! 1 network), reserved u8, the ceiling u32 and the current bitrate u32 in kb/s of the encoder,
//! little-endian. A full notice has no reason; a limited or floor notice has the network as its
//! reason.

use std::time::{Duration, Instant};

use super::rate_control::LinkState;

/// Control message type of link notices, both ways.
pub const LINK_NOTICE_MESSAGE: u16 = 0x5538;

const VERSION: u8 = 1;
const ENABLED: u8 = 1;
const REASON_NONE: u8 = 0;
const REASON_NETWORK: u8 = 1;

/// The least time between two notices.
const INTERVAL: Duration = Duration::from_secs(1);

/// Parses a request: whether the client wants notices. `None` for a request this host does not
/// read.
pub fn parse_request(body: &[u8]) -> Option<bool> {
	(body.len() >= 4 && body[0] == VERSION).then(|| body[1] & ENABLED != 0)
}

/// Where the video bitrate stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LinkNotice {
	pub state: LinkState,
	/// The encoder's bitrate for the client's bitrate, in kb/s.
	pub ceiling_kbps: u32,
	/// The encoder's bitrate now, in kb/s.
	pub current_kbps: u32,
}

impl LinkNotice {
	pub fn encode(&self) -> [u8; 12] {
		let (state, reason) = match self.state {
			LinkState::Full => (0, REASON_NONE),
			LinkState::Limited => (1, REASON_NETWORK),
			LinkState::Floor => (2, REASON_NETWORK),
		};
		let mut body = [0; 12];
		body[0] = VERSION;
		body[1] = state;
		body[2] = reason;
		// The client rejects a zero bitrate.
		body[4..8].copy_from_slice(&self.ceiling_kbps.max(1).to_le_bytes());
		body[8..12].copy_from_slice(&self.current_kbps.max(1).to_le_bytes());
		body
	}
}

/// The notices of one client that asked for them.
pub(crate) struct LinkNotices {
	/// The last notice sent, and when. Before the first, the client takes the link as full.
	sent: Option<(LinkNotice, Instant)>,
}

impl LinkNotices {
	pub fn new() -> Self {
		Self { sent: None }
	}

	/// The notice to send now, when `notice` differs from the last one sent and a second passed
	/// since it.
	pub fn poll(&mut self, notice: LinkNotice, now: Instant) -> Option<[u8; 12]> {
		let changed = match self.sent {
			Some((sent, at)) => sent != notice && now.saturating_duration_since(at) >= INTERVAL,
			None => notice.state != LinkState::Full,
		};
		if !changed {
			return None;
		}
		self.sent = Some((notice, now));
		Some(notice.encode())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn notice(state: LinkState, current_kbps: u32) -> LinkNotice {
		LinkNotice {
			state,
			ceiling_kbps: 20_000,
			current_kbps,
		}
	}

	#[test]
	fn a_request_turns_notices_on_and_off() {
		assert_eq!(parse_request(&[1, 1, 0, 0]), Some(true));
		assert_eq!(parse_request(&[1, 0, 0, 0]), Some(false));
		assert_eq!(parse_request(&[2, 1, 0, 0]), None);
		assert_eq!(parse_request(&[1, 1]), None);
	}

	#[test]
	fn a_notice_has_the_clients_layout() {
		let body = notice(LinkState::Limited, 8_000).encode();
		assert_eq!(body[..4], [1, 1, 1, 0]);
		assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 20_000);
		assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 8_000);
		assert_eq!(notice(LinkState::Full, 20_000).encode()[..4], [1, 0, 0, 0]);
		assert_eq!(notice(LinkState::Floor, 1_000).encode()[..4], [1, 2, 1, 0]);
	}

	#[test]
	fn a_full_link_sends_nothing_until_it_changes() {
		let start = Instant::now();
		let mut notices = LinkNotices::new();
		assert_eq!(notices.poll(notice(LinkState::Full, 20_000), start), None);
		assert!(notices.poll(notice(LinkState::Limited, 15_000), start).is_some());
	}

	#[test]
	fn notices_come_at_most_once_a_second_with_the_newest() {
		let start = Instant::now();
		let mut notices = LinkNotices::new();
		assert!(notices.poll(notice(LinkState::Limited, 15_000), start).is_some());
		let soon = start + Duration::from_millis(400);
		assert_eq!(notices.poll(notice(LinkState::Limited, 12_000), soon), None);
		let later = start + Duration::from_millis(1100);
		let body = notices.poll(notice(LinkState::Limited, 10_000), later).unwrap();
		assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 10_000);
		// Nothing new: nothing sent.
		assert_eq!(notices.poll(notice(LinkState::Limited, 10_000), later + INTERVAL), None);
		// Back to full.
		let body = notices.poll(notice(LinkState::Full, 20_000), later + INTERVAL).unwrap();
		assert_eq!(body[1], 0);
	}
}
