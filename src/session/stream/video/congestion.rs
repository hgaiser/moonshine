//! Congestion control from the client's packet arrival reports (control message 0x5547).
//!
//! Every video datagram has an id the client can read without decrypting it: the low 16 bits of
//! the IV counter for encrypted video, the RTP sequence number otherwise. The video sender keeps
//! the time it sent each id ([`SendLog`]); the client reports, for a run of ids, whether and when
//! each arrived ([`ArrivalReport`]). [`CongestionController`] joins the two: packets lost, or a
//! one-way delay that grows (a queue filling on the path), lower the bitrate; a clean path raises
//! it again, up to the bitrate the client chose.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Control message type of an arrival report.
pub const TRANSPORT_FEEDBACK_MESSAGE: u16 = 0x5547;

/// The unit of a report's arrival offsets, in µs.
const TICK_US: u32 = 4;

/// An entry for a packet that did not arrive.
const NOT_RECEIVED: u16 = 0xFFFF;

/// The largest offset an entry holds (about 262 ms). The client puts it on a packet that arrived
/// later than that after the report's first one, so it gives no arrival time.
const MAX_OFFSET: u16 = 0xFFFE;

/// What a report says about one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
	/// It did not arrive.
	Lost,
	/// It arrived at this time on the client's clock (µs).
	At(u32),
	/// It arrived, too long after the report's first packet for its offset to say when.
	Late,
}

/// The most entries a report has.
const MAX_ENTRIES: usize = 480;

/// When each video datagram id was sent, in µs since the stream started (low 32 bits).
pub(crate) struct SendLog {
	start: Instant,
	times: Box<[AtomicU32]>,
}

impl SendLog {
	pub fn new() -> Self {
		Self {
			start: Instant::now(),
			times: (0..=u16::MAX).map(|_| AtomicU32::new(0)).collect(),
		}
	}

	/// The id of a datagram, before any decryption.
	pub fn packet_id(datagram: &[u8], encrypted: bool) -> Option<u16> {
		if encrypted {
			Some(u16::from_le_bytes([*datagram.first()?, *datagram.get(1)?]))
		} else {
			Some(u16::from_be_bytes([*datagram.get(2)?, *datagram.get(3)?]))
		}
	}

	/// Note that the datagram `id` was sent now.
	pub fn record(&self, id: u16, now: Instant) {
		let micros = now.saturating_duration_since(self.start).as_micros() as u32;
		self.times[usize::from(id)].store(micros, Ordering::Relaxed);
	}

	/// When the datagram `id` was last sent.
	fn sent_at(&self, id: u16) -> u32 {
		self.times[usize::from(id)].load(Ordering::Relaxed)
	}
}

/// One arrival report: a run of ids, every `stride`-th from `base`, and when each arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrivalReport {
	pub base: u16,
	pub stride: u16,
	/// The client's clock, in µs (low 32 bits), that the offsets count from.
	pub base_arrival: u32,
	/// Per entry: the arrival offset in [`TICK_US`] units, or [`NOT_RECEIVED`].
	pub offsets: Vec<u16>,
}

impl ArrivalReport {
	/// Parses a report: version u8 (1), flags u8, count u16, base u16, stride u16, sequence u32,
	/// base arrival u32, late u16, reserved u16, then `count` offsets (u16), little-endian.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 20 || body[0] == 0 {
			return None;
		}
		let u16_at = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
		let count = usize::from(u16_at(2));
		let stride = u16_at(6);
		if count == 0 || count > MAX_ENTRIES || stride == 0 || body.len() < 20 + 2 * count {
			return None;
		}
		Some(Self {
			base: u16_at(4),
			stride,
			base_arrival: u32::from_le_bytes(body[12..16].try_into().expect("four bytes")),
			offsets: (0..count).map(|i| u16_at(20 + 2 * i)).collect(),
		})
	}

	/// The id of each entry, and whether and when it arrived.
	fn entries(&self) -> impl Iterator<Item = (u16, Arrival)> + '_ {
		self.offsets.iter().enumerate().map(|(index, &offset)| {
			let id = self.base.wrapping_add((index as u16).wrapping_mul(self.stride));
			let arrival = match offset {
				NOT_RECEIVED => Arrival::Lost,
				MAX_OFFSET => Arrival::Late,
				offset => Arrival::At(self.base_arrival.wrapping_add(u32::from(offset) * TICK_US)),
			};
			(id, arrival)
		})
	}
}

/// What one report says about the path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathSample {
	/// The share of the report's packets that did not arrive.
	pub loss: f64,
	/// How much longer the packets took than the fastest ones of the last seconds: the queue on
	/// the path. `None` when no packet arrived.
	pub queue: Option<Duration>,
}

/// How long the fastest one-way delay is remembered, as the delay of an empty path.
const BASELINE_WINDOW: Duration = Duration::from_secs(10);

/// Loss or queueing above these lowers the bitrate.
const HIGH_LOSS: f64 = 0.10;
const HIGH_QUEUE: Duration = Duration::from_millis(40);

/// Loss and queueing below these let the bitrate rise.
const LOW_LOSS: f64 = 0.02;
const LOW_QUEUE: Duration = Duration::from_millis(10);

/// A decrease takes this much off; an increase adds this much.
const DECREASE: f64 = 0.85;
const INCREASE: f64 = 1.05;

/// The least time between two decreases, so one congestion event is not counted twice, and
/// between two increases.
const DECREASE_INTERVAL: Duration = Duration::from_millis(300);
const INCREASE_INTERVAL: Duration = Duration::from_secs(1);

/// The path must be clean this long before the bitrate rises after a decrease.
const HOLD_AFTER_DECREASE: Duration = Duration::from_secs(2);

/// The controller never goes below this, in kb/s.
const MIN_KBPS: u32 = 1_000;

/// A delay- and loss-based bitrate controller for one stream.
pub(crate) struct CongestionController {
	/// The bitrate the client chose, in kb/s: the controller never goes above it.
	ceiling_kbps: u32,
	/// The bitrate the controller allows now.
	estimate_kbps: u32,
	/// The lowest one-way delay (client arrival minus host send, an arbitrary clock offset
	/// included) per second, for the last [`BASELINE_WINDOW`].
	minimums: Vec<(Instant, u32)>,
	last_decrease: Option<Instant>,
	last_increase: Option<Instant>,
}

impl CongestionController {
	pub fn new(ceiling_kbps: u32) -> Self {
		Self {
			ceiling_kbps,
			estimate_kbps: ceiling_kbps,
			minimums: Vec::new(),
			last_decrease: None,
			last_increase: None,
		}
	}

	/// What a report says about the path, given when the host sent each id.
	pub fn sample(&mut self, report: &ArrivalReport, log: &SendLog, now: Instant) -> PathSample {
		let mut lost = 0usize;
		let mut delays = Vec::with_capacity(report.offsets.len());
		for (id, arrival) in report.entries() {
			match arrival {
				Arrival::At(arrival) => delays.push(arrival.wrapping_sub(log.sent_at(id))),
				Arrival::Lost => lost += 1,
				// Its offset is capped, so its delay would look too short: as the baseline, that
				// would make every later packet look queued.
				Arrival::Late => {},
			}
		}
		let loss = lost as f64 / report.offsets.len() as f64;

		// The one-way delays share an unknown clock offset, so only their differences count;
		// wrapping differences keep that true across the 32-bit clocks' wrap.
		let queue = lowest(delays.iter().copied()).map(|fastest| {
			self.remember(fastest, now);
			let baseline = lowest(self.minimums.iter().map(|(_, delay)| *delay)).unwrap_or(fastest);
			let mut queues: Vec<u32> = delays
				.iter()
				.map(|&delay| delay.wrapping_sub(baseline).min(i32::MAX as u32))
				.collect();
			queues.sort_unstable();
			Duration::from_micros(u64::from(queues[queues.len() / 2]))
		});
		PathSample { loss, queue }
	}

	/// The bitrate after a sample, in kb/s, when it changes.
	pub fn update(&mut self, sample: PathSample, now: Instant) -> Option<u32> {
		let since = |at: Option<Instant>| at.map_or(Duration::MAX, |at| now.saturating_duration_since(at));
		let queue = sample.queue.unwrap_or_default();
		let previous = self.estimate_kbps;
		if sample.loss > HIGH_LOSS || queue > HIGH_QUEUE {
			if since(self.last_decrease) >= DECREASE_INTERVAL {
				self.estimate_kbps =
					((f64::from(self.estimate_kbps) * DECREASE) as u32).max(MIN_KBPS.min(self.ceiling_kbps));
				self.last_decrease = Some(now);
			}
		} else if sample.loss < LOW_LOSS
			&& queue < LOW_QUEUE
			&& since(self.last_decrease) >= HOLD_AFTER_DECREASE
			&& since(self.last_increase) >= INCREASE_INTERVAL
		{
			self.estimate_kbps = ((f64::from(self.estimate_kbps) * INCREASE).ceil() as u32).min(self.ceiling_kbps);
			self.last_increase = Some(now);
		}
		(self.estimate_kbps != previous).then_some(self.estimate_kbps)
	}

	fn remember(&mut self, delay: u32, now: Instant) {
		self.minimums
			.retain(|(at, _)| now.saturating_duration_since(*at) < BASELINE_WINDOW);
		match self.minimums.last_mut() {
			Some((at, minimum)) if now.saturating_duration_since(*at) < Duration::from_secs(1) => {
				if (delay.wrapping_sub(*minimum) as i32) < 0 {
					*minimum = delay;
				}
			},
			_ => self.minimums.push((now, delay)),
		}
	}
}

/// The lowest of one-way delays that share a wrapping 32-bit clock.
fn lowest(delays: impl Iterator<Item = u32>) -> Option<u32> {
	delays.reduce(|low, delay| {
		if (delay.wrapping_sub(low) as i32) < 0 {
			delay
		} else {
			low
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn report(base: u16, base_arrival: u32, offsets: &[u16]) -> Vec<u8> {
		let mut body = vec![1, 0];
		body.extend((offsets.len() as u16).to_le_bytes());
		body.extend(base.to_le_bytes());
		body.extend(1u16.to_le_bytes());
		body.extend(0u32.to_le_bytes());
		body.extend(base_arrival.to_le_bytes());
		body.extend([0, 0, 0, 0]);
		for offset in offsets {
			body.extend(offset.to_le_bytes());
		}
		body
	}

	#[test]
	fn a_report_parses() {
		let parsed = ArrivalReport::parse(&report(65535, 1000, &[0, NOT_RECEIVED, 25])).unwrap();
		let entries: Vec<_> = parsed.entries().collect();
		assert_eq!(
			entries,
			[(65535, Arrival::At(1000)), (0, Arrival::Lost), (1, Arrival::At(1100))]
		);
		assert_eq!(ArrivalReport::parse(&report(0, 0, &[])), None);
		assert_eq!(ArrivalReport::parse(&report(0, 0, &[1, 2])[..21]), None);
	}

	#[test]
	fn the_id_comes_from_the_iv_or_the_rtp_sequence() {
		assert_eq!(SendLog::packet_id(&[0x34, 0x12, 0, 0], true), Some(0x1234));
		assert_eq!(SendLog::packet_id(&[0x80, 0x60, 0x12, 0x34], false), Some(0x1234));
		assert_eq!(SendLog::packet_id(&[0], true), None);
	}

	/// A report of `count` packets from `base`, sent 1 ms apart, that each took `delay_us` µs
	/// (plus a clock offset), every `lose`-th lost.
	fn path(log: &SendLog, base: u16, count: u16, delay_us: u32, lose: Option<u16>, now: Instant) -> ArrivalReport {
		let start = now - Duration::from_millis(u64::from(count));
		let clock_offset = 3_000_000_000u32;
		let mut offsets = Vec::new();
		let first_arrival = (start.duration_since(log.start).as_micros() as u32)
			.wrapping_add(clock_offset)
			.wrapping_add(delay_us);
		for i in 0..count {
			let sent = start + Duration::from_millis(u64::from(i));
			log.record(base.wrapping_add(i), sent);
			if lose.is_some_and(|every| i % every == 0) {
				offsets.push(NOT_RECEIVED);
			} else {
				offsets.push((i as u32 * 1000 / TICK_US).min(u32::from(MAX_OFFSET)) as u16);
			}
		}
		ArrivalReport {
			base,
			stride: 1,
			base_arrival: first_arrival,
			offsets,
		}
	}

	#[test]
	fn loss_and_queueing_lower_the_bitrate_and_a_clean_path_raises_it() {
		let log = SendLog::new();
		let mut controller = CongestionController::new(20_000);
		let mut now = Instant::now() + Duration::from_secs(1);

		// A clean path at the ceiling stays there.
		let sample = controller.sample(&path(&log, 0, 50, 5_000, None, now), &log, now);
		assert_eq!(sample.loss, 0.0);
		assert_eq!(sample.queue, Some(Duration::ZERO));
		assert_eq!(controller.update(sample, now), None);

		// A fifth of the packets lost: lower.
		now += Duration::from_millis(500);
		let sample = controller.sample(&path(&log, 50, 50, 5_000, Some(5), now), &log, now);
		assert_eq!(sample.loss, 0.2);
		assert_eq!(controller.update(sample, now), Some(17_000));

		// The delay 60 ms above the fastest: a queue, lower again.
		now += Duration::from_millis(500);
		let sample = controller.sample(&path(&log, 100, 50, 65_000, None, now), &log, now);
		assert_eq!(sample.queue, Some(Duration::from_millis(60)));
		assert_eq!(controller.update(sample, now), Some(14_450));

		// Clean again: it waits, then rises a step per second, never above the ceiling.
		now += Duration::from_millis(500);
		let sample = controller.sample(&path(&log, 150, 50, 5_000, None, now), &log, now);
		assert_eq!(controller.update(sample, now), None);
		now += Duration::from_secs(2);
		let sample = controller.sample(&path(&log, 200, 50, 5_000, None, now), &log, now);
		assert_eq!(controller.update(sample, now), Some(15_173));
		for _ in 0..20 {
			now += Duration::from_secs(1);
			controller.update(sample, now);
		}
		assert_eq!(controller.estimate_kbps, 20_000);
	}

	#[test]
	fn a_packet_after_a_pause_does_not_lower_the_baseline() {
		let log = SendLog::new();
		let mut controller = CongestionController::new(20_000);
		let mut now = Instant::now() + Duration::from_secs(1);
		let sample = controller.sample(&path(&log, 0, 50, 5_000, None, now), &log, now);
		assert_eq!(controller.update(sample, now), None);

		// One packet, then nothing for 600 ms (no new frames), then the next one: the client
		// caps the second offset, so it carries no arrival time.
		now += Duration::from_millis(700);
		let first = now - Duration::from_millis(600);
		log.record(50, first);
		log.record(51, now);
		let first_arrival = (first.duration_since(log.start).as_micros() as u32)
			.wrapping_add(3_000_000_000)
			.wrapping_add(5_000);
		let report = ArrivalReport {
			base: 50,
			stride: 1,
			base_arrival: first_arrival,
			offsets: vec![0, MAX_OFFSET],
		};
		let sample = controller.sample(&report, &log, now);
		assert_eq!(sample.loss, 0.0);
		assert_eq!(sample.queue, Some(Duration::ZERO));

		// The path is as fast as before: no queue, and the bitrate stays.
		now += Duration::from_millis(100);
		let sample = controller.sample(&path(&log, 52, 50, 5_000, None, now), &log, now);
		assert_eq!(sample.queue, Some(Duration::ZERO));
		assert_eq!(controller.update(sample, now), None);
	}
}
