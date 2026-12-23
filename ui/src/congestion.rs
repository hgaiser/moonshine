//! Congestion control for the browser stream: BBR, with a window that never falls below what the
//! stream itself needs.
//!
//! Quinn's BBR enters ProbeRTT every 10 seconds when the connection is not app-limited. For at
//! least 200 ms the window is then 0.75 of the estimated bandwidth-delay product. On a LAN the
//! round trip is below 1 ms, so this window is a few kB, while one frame at a high bitrate is
//! hundreds of kB: the frames queue, and the pipeline drops captures every 10 seconds.
//!
//! The stream has a fixed bitrate, which the encoder keeps. So the window here is at least the
//! stream's rate over [`MIN_FLOOR_TIME`] or two round trips, whichever is longer. Above that floor
//! BBR decides as before. Below it, BBR's lower window does not apply: not in ProbeRTT, and not
//! when its bandwidth estimate falls below the stream's rate. On a link slower than the stream,
//! the floor lets data queue at the bottleneck before the window fills (about 150 ms with a
//! 50 ms round trip and a link at half the rate), and then the bottleneck drops packets. The
//! sender's own limit (`MAX_QUEUED_FRAMES` in `stream`) still makes the pipeline drop captures.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use quinn_proto::RttEstimator;
use quinn_proto::congestion::{BbrConfig, Controller, ControllerFactory, ControllerMetrics};

/// The shortest time of the stream's rate that the window holds. Longer than a frame at 60 fps,
/// so a whole frame can be in flight.
const MIN_FLOOR_TIME: Duration = Duration::from_millis(20);

/// Makes a [`StreamController`] for each connection. Its rate is 0 (no floor) until
/// [`set_stream_rate`] sets it.
#[derive(Debug, Default)]
pub(crate) struct StreamControllerFactory {
	bbr: Arc<BbrConfig>,
}

impl ControllerFactory for StreamControllerFactory {
	fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
		Box::new(StreamController {
			inner: self.bbr.clone().build(now, current_mtu),
			rate: Arc::new(AtomicU64::new(0)),
			min_rtt: Duration::ZERO,
		})
	}
}

/// BBR with a floor under its window.
struct StreamController {
	inner: Box<dyn Controller>,
	/// The stream's rate in bytes per second. Shared with the clones that
	/// [`quinn::Connection::congestion_state`](wtransport::quinn::Connection::congestion_state)
	/// gives, so [`set_stream_rate`] can set it.
	rate: Arc<AtomicU64>,
	min_rtt: Duration,
}

impl StreamController {
	fn floor(&self) -> u64 {
		let time = (self.min_rtt * 2).max(MIN_FLOOR_TIME);
		let rate = self.rate.load(Ordering::Relaxed);
		(u128::from(rate) * time.as_micros() / 1_000_000)
			.try_into()
			.unwrap_or(u64::MAX)
	}
}

impl Controller for StreamController {
	fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
		self.inner.on_sent(now, bytes, last_packet_number);
	}

	fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
		self.min_rtt = rtt.min();
		self.inner.on_ack(now, sent, bytes, app_limited, rtt);
	}

	fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_packet_num_acked: Option<u64>) {
		self.inner
			.on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
	}

	fn on_congestion_event(&mut self, now: Instant, sent: Instant, is_persistent_congestion: bool, lost_bytes: u64) {
		self.inner
			.on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
	}

	fn on_mtu_update(&mut self, new_mtu: u16) {
		self.inner.on_mtu_update(new_mtu);
	}

	fn window(&self) -> u64 {
		self.inner.window().max(self.floor())
	}

	fn metrics(&self) -> ControllerMetrics {
		let mut metrics = self.inner.metrics();
		metrics.congestion_window = self.window();
		metrics
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(Self {
			inner: self.inner.clone_box(),
			rate: self.rate.clone(),
			min_rtt: self.min_rtt,
		})
	}

	fn initial_window(&self) -> u64 {
		self.inner.initial_window()
	}

	fn into_any(self: Box<Self>) -> Box<dyn Any> {
		self
	}
}

/// Set the stream's rate, in bytes per second, as the floor of the connection's window. Returns
/// false when the connection does not use a [`StreamController`].
pub(crate) fn set_stream_rate(connection: &wtransport::quinn::Connection, bytes_per_second: u64) -> bool {
	set_rate(connection.congestion_state(), bytes_per_second)
}

fn set_rate(controller: Box<dyn Controller>, bytes_per_second: u64) -> bool {
	match controller.into_any().downcast::<StreamController>() {
		Ok(controller) => {
			controller.rate.store(bytes_per_second, Ordering::Relaxed);
			true
		},
		Err(_) => false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_rate_is_a_floor_under_the_window() {
		let factory = Arc::new(StreamControllerFactory::default());
		let controller = factory.build(Instant::now(), 1200);
		let bbr = controller.window();

		// The clone shares the rate, as the one from `congestion_state` does.
		let high = 100_000_000; // 800 Mbit/s: 20 ms of it is 2 MB, above BBR's initial window.
		assert!(set_rate(controller.clone_box(), high));
		assert_eq!(controller.window(), high / 50);
		assert_eq!(controller.metrics().congestion_window, high / 50);

		// Below BBR's window the floor changes nothing.
		assert!(set_rate(controller.clone_box(), 1000));
		assert_eq!(controller.window(), bbr);
	}

	#[test]
	fn other_controllers_are_left_alone() {
		let bbr = Arc::new(BbrConfig::default()).build(Instant::now(), 1200);
		assert!(!set_rate(bbr, 1000));
	}
}
