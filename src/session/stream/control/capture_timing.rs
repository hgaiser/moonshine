//! Capture timing for Nightjar clients (the capture-timing extension of Vibepollo, which
//! Nightjar reads).
//!
//! A client that opts in with `x-ml-video.captureTiming:1` gets the time each frame was captured,
//! eight bytes (little-endian microseconds) after the frame header of the frame's first packet.
//! To put those times on its own clock it sends clock probes (0x5510, eight bytes: its own time),
//! and the host answers each at once (0x5511, unsequenced): the probe's time, when the host got
//! it and when the host answered, on the clock of the capture times.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A client's clock probe. Foundation Sunshine's 12-byte FEC summary has the same type; the
/// length tells them apart.
pub const CLOCK_REQUEST_MESSAGE: u16 = 0x5510;
/// The host's answer to a clock probe.
pub const CLOCK_REPLY_MESSAGE: u16 = 0x5511;
/// The size of a clock probe.
const CLOCK_REQUEST_BYTES: usize = 8;

/// The microseconds of `at` on the host's capture clock: a monotonic clock that starts a minute
/// before its first use, so that frames captured just before still get a time. 0 (no time) for
/// anything earlier.
pub fn host_micros(at: Instant) -> u64 {
	static EPOCH: OnceLock<Instant> = OnceLock::new();
	let epoch = EPOCH.get_or_init(|| {
		let now = Instant::now();
		now.checked_sub(Duration::from_secs(60)).unwrap_or(now)
	});
	at.saturating_duration_since(*epoch).as_micros() as u64
}

/// The answer to a clock probe `body` that arrived at `received`, sent now; `None` for a body
/// that is not a clock probe.
pub fn clock_reply(body: &[u8], received: Instant) -> Option<[u8; 24]> {
	let client_us: [u8; CLOCK_REQUEST_BYTES] = body.try_into().ok()?;
	let mut reply = [0; 24];
	reply[0..8].copy_from_slice(&client_us);
	reply[8..16].copy_from_slice(&host_micros(received).to_le_bytes());
	reply[16..24].copy_from_slice(&host_micros(Instant::now()).to_le_bytes());
	Some(reply)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_probe_gets_its_time_back_with_the_host_times() {
		let received = Instant::now();
		let reply = clock_reply(&1234u64.to_le_bytes(), received).unwrap();
		assert_eq!(u64::from_le_bytes(reply[0..8].try_into().unwrap()), 1234);
		let receive = u64::from_le_bytes(reply[8..16].try_into().unwrap());
		let send = u64::from_le_bytes(reply[16..24].try_into().unwrap());
		assert!(receive >= 60_000_000 - 1_000_000);
		assert!(send >= receive);
	}

	#[test]
	fn a_fec_summary_is_no_probe() {
		assert_eq!(clock_reply(&[0; 12], Instant::now()), None);
		assert_eq!(clock_reply(&[0; 7], Instant::now()), None);
	}

	#[test]
	fn times_before_the_clock_are_zero() {
		let now = Instant::now();
		host_micros(now);
		if let Some(long_ago) = now.checked_sub(Duration::from_secs(3600)) {
			assert_eq!(host_micros(long_ago), 0);
		}
	}
}
