//! Pacing of the video packets for a client that tells how fast its link is.
//!
//! A frame normally leaves in one burst, at the speed of the host's link. A client on a slower
//! link then depends on a switch that can hold the burst. A client that knows its wired link's
//! speed (`x-ss-video[0].pyrowaveLinkMbps`) or a pace that it measured
//! (`x-ss-video[0].pyrowavePaceMbps`, for PyroWave) gets each frame in small groups at that
//! pace. This costs no time on arrival, as the client's link carries it no faster.
//!
//! A client that loses frames gets a pace too (see `loss_pace`).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use tokio::io::unix::AsyncFd;

/// The packets that leave together: a small buffer on the way must hold them. A USB 2.0 network
/// adapter drops the rest of a group of more than about 16 KB, whatever the pace.
const GROUP: Duration = Duration::from_micros(250);
/// The share of a link's speed the pace takes.
const LINK_SHARE: f64 = 0.95;
/// A pace stays this far above the stream's bitrate, so the frames cannot queue up.
const ABOVE_BITRATE: f64 = 1.25;
/// UDP and IPv4 headers, and Ethernet with its gap and preamble.
const HEADERS: usize = 8 + 20 + 38;

/// The pace, in bits per second, for a stream of `bitrate` with what its client told: its link's
/// speed and the pace that it measured, in Mb/s (0: unknown). `host_mbps` is the speed of the
/// host's own link; when that is no faster than the client's, it is pace enough.
pub fn pace(link_mbps: u32, measured_mbps: u32, host_mbps: u32, bitrate: usize) -> Option<u64> {
	let mbps = if measured_mbps > 0 {
		f64::from(measured_mbps)
	} else if link_mbps > 0 && (host_mbps == 0 || host_mbps > link_mbps) {
		f64::from(link_mbps) * LINK_SHARE
	} else {
		return None;
	};
	Some(((mbps * 1e6) as u64).max(least(bitrate)))
}

/// The least pace, in bits per second, for a stream of `bitrate`.
pub fn least(bitrate: usize) -> u64 {
	(bitrate as f64 * ABOVE_BITRATE) as u64
}

/// Says when each group of packets may leave.
pub(super) struct Pacer {
	/// The pace of the client's link; `None`: as fast as the packets go.
	link: Option<u64>,
	/// Whether lost frames slow the packets down.
	after_loss: bool,
	bits_per_second: u64,
	/// When the packets given out so far are through.
	free_at: Instant,
	timer: Option<Timer>,
}

impl Pacer {
	pub fn new(link: Option<u64>, after_loss: bool) -> Self {
		let timer = Timer::new()
			.map_err(|e| tracing::warn!("No fine timer for the video's pace: {e}"))
			.ok();
		Self {
			link,
			after_loss,
			bits_per_second: 0,
			free_at: Instant::now(),
			timer,
		}
	}

	/// How many packets of `size` bytes make a group, for the next frame, with the pace after
	/// lost frames and the least one that the link's pace may have. `None`: the whole frame goes
	/// at once.
	pub fn group(&mut self, size: usize, loss_pace: Option<u64>, least: u64) -> Option<usize> {
		let link = self.link.map(|link| link.max(least));
		let loss_pace = loss_pace.filter(|_| self.after_loss);
		let pace = match (link, loss_pace) {
			(Some(link), Some(pace)) => link.min(pace),
			(Some(pace), None) | (None, Some(pace)) => pace,
			(None, None) => return None,
		};
		self.bits_per_second = pace;
		let bytes = pace / 8 * GROUP.as_micros() as u64 / 1_000_000;
		Some((bytes as usize / (size + HEADERS)).max(1))
	}

	/// A new stream epoch owes no send time to the abandoned frame.
	pub fn reset(&mut self) {
		self.free_at = Instant::now();
	}

	/// When `count` packets of `size` bytes may leave, asked at `now`.
	fn reserve(&mut self, count: usize, size: usize, now: Instant) -> Instant {
		let at = self.free_at.max(now);
		let bits = (count * (size + HEADERS) * 8) as f64;
		self.free_at = at + Duration::from_secs_f64(bits / self.bits_per_second as f64);
		at
	}

	/// Wait until `count` packets of `size` bytes may leave.
	pub async fn wait(&mut self, count: usize, size: usize) {
		let now = Instant::now();
		let at = self.reserve(count, size, now);
		if at > now {
			match &self.timer {
				Some(timer) => timer.sleep(at - now).await,
				None => tokio::time::sleep(at - now).await,
			}
		}
	}
}

/// A timer that is more precise than Tokio's, which rounds up to whole milliseconds.
struct Timer(AsyncFd<OwnedFd>);

impl Timer {
	fn new() -> std::io::Result<Self> {
		// SAFETY: timerfd_create takes no pointers; its result is checked.
		let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
		if fd < 0 {
			return Err(std::io::Error::last_os_error());
		}
		// SAFETY: a new descriptor that nothing else owns.
		AsyncFd::new(unsafe { OwnedFd::from_raw_fd(fd) }).map(Self)
	}

	async fn sleep(&self, duration: Duration) {
		let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
		let spec = libc::itimerspec {
			it_interval: zero,
			it_value: libc::timespec {
				tv_sec: duration.as_secs() as libc::time_t,
				// Zero in both would stop the timer.
				tv_nsec: libc::c_long::from(duration.subsec_nanos().max(1)),
			},
		};
		// SAFETY: the descriptor is an open timer, and `spec` lives through the call.
		if unsafe { libc::timerfd_settime(self.0.as_raw_fd(), 0, &spec, std::ptr::null_mut()) } != 0 {
			return;
		}
		let _ = self
			.0
			.async_io(tokio::io::Interest::READABLE, |fd| {
				let mut expirations = 0u64;
				// SAFETY: the buffer takes the eight bytes a timer gives.
				let read = unsafe { libc::read(fd.as_raw_fd(), (&raw mut expirations).cast(), 8) };
				if read < 0 {
					Err(std::io::Error::last_os_error())
				} else {
					Ok(())
				}
			})
			.await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_slowest_link_sets_the_pace() {
		const BITRATE: usize = 50_000_000;
		assert_eq!(pace(0, 0, 10_000, BITRATE), None);
		assert_eq!(pace(1000, 0, 2500, BITRATE), Some(950_000_000));
		// The host's link is no faster, or its speed is unknown.
		assert_eq!(pace(1000, 0, 1000, BITRATE), None);
		assert_eq!(pace(1000, 0, 0, BITRATE), Some(950_000_000));
		// A measured pace goes over the link's speed.
		assert_eq!(pace(1000, 700, 1000, BITRATE), Some(700_000_000));
		// Never too slow for the stream.
		assert_eq!(pace(100, 0, 1000, 200_000_000), Some(250_000_000));
	}

	#[tokio::test]
	async fn a_reset_clears_the_previous_frames_reservation() {
		let mut pacer = Pacer::new(Some(100_000_000), false);
		pacer.group(1408, None, 0).unwrap();
		pacer.reserve(1, 1408, Instant::now() + Duration::from_secs(1));
		pacer.reset();
		let now = Instant::now();
		assert_eq!(pacer.reserve(1, 1408, now), now);
	}

	#[tokio::test]
	async fn the_pace_after_lost_frames_has_small_groups() {
		let mut pacer = Pacer::new(None, true);
		assert_eq!(pacer.group(1440, None, 0), None);
		assert_eq!(pacer.group(1440, Some(225_000_000), 0), Some(4));
		assert_eq!(Pacer::new(None, false).group(1440, Some(225_000_000), 0), None);
		// The slower pace counts.
		assert_eq!(
			Pacer::new(Some(100_000_000), true).group(1440, Some(225_000_000), 0),
			Some(2)
		);
		// The link's own pace has small groups too: 228 Mb/s is a USB 2.0 adapter's.
		assert_eq!(Pacer::new(Some(228_000_000), true).group(1440, None, 0), Some(4));
		assert_eq!(Pacer::new(Some(228_000_000), true).group(1408, None, 0), Some(4));
	}

	#[tokio::test]
	async fn groups_leave_at_the_pace() {
		let mut pacer = Pacer::new(Some(1_000_000_000), true);
		let group = pacer.group(1440, None, 0).unwrap();
		assert_eq!(group, 20);
		let start = Instant::now();
		for _ in 0..41 {
			pacer.wait(group, 1440).await;
		}
		let took = start.elapsed();
		assert!(took >= Duration::from_millis(9), "{took:?}");
		assert!(took < Duration::from_millis(30), "{took:?}");
		// After a pause a group leaves at once, and only that one.
		let now = Instant::now() + Duration::from_millis(50);
		assert_eq!(pacer.reserve(group, 1440, now), now);
		assert!(pacer.reserve(group, 1440, now) > now);
	}
}
