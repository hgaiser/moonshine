//! Wi-Fi keep-awake: while the video is idle, the host sends a 4-byte datagram on the video
//! socket every few milliseconds, so a phone's Wi-Fi power saving does not put the radio to
//! sleep between frames and deliver the stream in bursts.
//!
//! A client asks for it in ANNOUNCE with `x-rl-video[0].wifiKeepAwake:<ms>`; the host offers it
//! with `WifiKeepAwakeVersion` in serverinfo and `a=x-rl-video.wifiKeepAwake:1` in DESCRIBE. The
//! datagram is shorter than an RTP header, so the client drops it before it decrypts anything.

use std::time::Duration;

/// The datagram sent in idle gaps.
pub const DATAGRAM: [u8; 4] = *b"RLKA";

/// The protocol version in serverinfo and DESCRIBE.
pub const VERSION: u8 = 1;

/// The gap the host fills when the player tries keep-awake during the stream.
pub const TRIAL_GAP: Duration = Duration::from_millis(5);

/// The shortest and longest gap a client may ask for, in milliseconds.
const INTERVAL_MS: std::ops::RangeInclusive<u32> = 2..=10;

/// The gap after which the host fills in, from the client's request in milliseconds: `None` for
/// 0 (off), otherwise the request within 2 to 10 ms.
pub fn interval(requested_ms: u32) -> Option<Duration> {
	(requested_ms != 0)
		.then(|| Duration::from_millis(u64::from(requested_ms.clamp(*INTERVAL_MS.start(), *INTERVAL_MS.end()))))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_request_is_off_or_within_two_to_ten_ms() {
		assert_eq!(interval(0), None);
		assert_eq!(interval(1), Some(Duration::from_millis(2)));
		assert_eq!(interval(5), Some(Duration::from_millis(5)));
		assert_eq!(interval(11), Some(Duration::from_millis(10)));
		assert_eq!(interval(u32::MAX), Some(Duration::from_millis(10)));
		assert_eq!(DATAGRAM.len(), 4);
	}
}
