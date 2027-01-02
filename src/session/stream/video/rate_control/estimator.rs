//! What the client's arrival reports say about the path: whether a queue grows, how fast video
//! arrives and is sent, and what kind of loss there is.
//!
//! The delay test follows Google Congestion Control (draft-ietf-rmcat-gcc): the datagrams of one
//! burst (one frame) are a group, also when they are paced. For each two groups, the difference
//! between the time between their last arrivals and the time between the sends of these datagrams
//! is the delay variation. A least-squares line through the smoothed sum of the variations gives
//! the trend, and an adaptive threshold says when the trend shows a queue that grows ("overuse").

use std::collections::VecDeque;
use std::time::Duration;

use crate::session::stream::video::congestion::{
	Arrival, ArrivalReport, FLAG_SKIPPED, MAX_ENTRIES, MAX_GAP_REPORTS, SendLog,
};

/// What the delay trend shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Usage {
	Normal,
	/// A queue grows: the stream sends more than the path takes.
	Overuse,
	/// A queue drains.
	Underuse,
}

/// What one report says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Observation {
	pub usage: Usage,
	/// The share of the report's packets (and of the ids it skipped) that did not arrive.
	pub loss: f64,
	/// The share lost outside runs: loss that FEC can repair, or the tails of bursts that a full
	/// queue drops.
	pub spread_loss: f64,
	/// The packets lost outside runs, and all packets the report counts.
	pub spread_lost: usize,
	pub counted: usize,
	/// A run of lost packets of at least [`OUTAGE_RUN`], or a skip.
	pub outage: bool,
	/// The video that arrived over the last [`RATE_WINDOW`], in bit/s.
	pub received_bps: Option<f64>,
	/// The video sent over the last [`RATE_WINDOW`], in bit/s.
	pub sent_bps: Option<f64>,
	/// The video sent over the last [`SENT_WINDOW`], in bit/s.
	pub sent_long_bps: Option<f64>,
}

/// The time over which the received and sent rates are measured.
pub(crate) const RATE_WINDOW: Duration = Duration::from_millis(500);

/// The time over which the sent rate limits increases.
pub(crate) const SENT_WINDOW: Duration = Duration::from_secs(2);

/// Lost packets in a row over at least this much send time are an outage, not random loss.
pub(crate) const OUTAGE_RUN: Duration = Duration::from_millis(30);

/// Groups in the trend line.
const TREND_WINDOW: usize = 20;

/// Smoothing of the summed delay variation.
const SMOOTHING: f64 = 0.9;

/// The trend's gain.
const TREND_GAIN: f64 = 4.0;

/// The adaptive threshold, in ms: its start, limits, and how fast it follows the trend up and down.
const THRESHOLD_START: f64 = 12.5;
const THRESHOLD_MIN: f64 = 6.0;
const THRESHOLD_MAX: f64 = 600.0;
const THRESHOLD_UP: f64 = 0.0087;
const THRESHOLD_DOWN: f64 = 0.039;

/// The trend must stay above the threshold this long to count as overuse, in ms.
const OVERUSE_TIME_MS: f64 = 10.0;

/// A 32-bit µs clock made monotonic and 64-bit, from differences of less than half its range.
#[derive(Default)]
struct Clock {
	last: Option<u32>,
	value: i64,
}

impl Clock {
	fn at(&mut self, time: u32) -> i64 {
		match self.last {
			None => self.value = 0,
			Some(last) => self.value += i64::from(time.wrapping_sub(last) as i32),
		}
		self.last = Some(time);
		self.value
	}

	fn reset(&mut self) {
		self.last = None;
	}
}

/// The datagrams of one burst. Paced datagrams are not compared with each other: they leave so
/// close together that jitter would look like a queue that grows.
#[derive(Clone, Copy, Debug)]
struct Group {
	burst: u32,
	/// When the datagram that arrived last was sent.
	send_us: i64,
	/// When its last datagram arrived; `None` when none arrived.
	arrival_us: Option<i64>,
	/// A datagram arrived without a time: the group's arrival is unknown.
	valid: bool,
	bytes: u64,
}

/// A group this many times larger than the usual ones is a burst (a key frame): it fills a queue
/// for a moment by design, so it is not compared with the groups around it.
const BURST: f64 = 4.0;

/// The least-squares trend of the delay variation over the last groups.
struct Trendline {
	first_arrival_ms: Option<f64>,
	accumulated_ms: f64,
	smoothed_ms: f64,
	samples: VecDeque<(f64, f64)>,
	deltas: usize,
}

impl Trendline {
	fn new() -> Self {
		Self {
			first_arrival_ms: None,
			accumulated_ms: 0.0,
			smoothed_ms: 0.0,
			samples: VecDeque::with_capacity(TREND_WINDOW + 1),
			deltas: 0,
		}
	}

	/// A delay variation of `variation_ms` for a group that arrived at `arrival_ms`. The trend,
	/// once the window is full.
	fn update(&mut self, arrival_ms: f64, variation_ms: f64) -> Option<f64> {
		let first = *self.first_arrival_ms.get_or_insert(arrival_ms);
		self.deltas = (self.deltas + 1).min(60);
		self.accumulated_ms += variation_ms;
		self.smoothed_ms = SMOOTHING * self.smoothed_ms + (1.0 - SMOOTHING) * self.accumulated_ms;
		self.samples.push_back((arrival_ms - first, self.smoothed_ms));
		if self.samples.len() > TREND_WINDOW {
			self.samples.pop_front();
		}
		if self.samples.len() < TREND_WINDOW {
			return None;
		}
		let n = self.samples.len() as f64;
		let mean_x = self.samples.iter().map(|(x, _)| x).sum::<f64>() / n;
		let mean_y = self.samples.iter().map(|(_, y)| y).sum::<f64>() / n;
		let (mut numerator, mut denominator) = (0.0, 0.0);
		for (x, y) in &self.samples {
			numerator += (x - mean_x) * (y - mean_y);
			denominator += (x - mean_x) * (x - mean_x);
		}
		let slope = if denominator > 0.0 {
			numerator / denominator
		} else {
			0.0
		};
		Some(slope * self.deltas as f64 * TREND_GAIN)
	}
}

/// Compares the trend with an adaptive threshold.
struct Detector {
	threshold_ms: f64,
	overuse_ms: f64,
	overuse_count: u32,
	previous_trend: f64,
	last_update_ms: Option<f64>,
	usage: Usage,
}

impl Detector {
	fn new() -> Self {
		Self {
			threshold_ms: THRESHOLD_START,
			overuse_ms: 0.0,
			overuse_count: 0,
			previous_trend: 0.0,
			last_update_ms: None,
			usage: Usage::Normal,
		}
	}

	fn detect(&mut self, trend: f64, send_delta_ms: f64, now_ms: f64) -> Usage {
		if trend > self.threshold_ms {
			self.overuse_ms += send_delta_ms;
			self.overuse_count += 1;
			if self.overuse_ms > OVERUSE_TIME_MS && self.overuse_count > 1 && trend >= self.previous_trend {
				self.overuse_ms = 0.0;
				self.overuse_count = 0;
				self.usage = Usage::Overuse;
			}
		} else if trend < -self.threshold_ms {
			self.overuse_ms = 0.0;
			self.overuse_count = 0;
			self.usage = Usage::Underuse;
		} else {
			self.overuse_ms = 0.0;
			self.overuse_count = 0;
			self.usage = Usage::Normal;
		}
		self.previous_trend = trend;
		self.adapt(trend, now_ms);
		self.usage
	}

	fn adapt(&mut self, trend: f64, now_ms: f64) {
		let last = self.last_update_ms.replace(now_ms).unwrap_or(now_ms);
		// A spike far above the threshold does not move it.
		if trend.abs() > self.threshold_ms + 15.0 {
			return;
		}
		let k = if trend.abs() < self.threshold_ms {
			THRESHOLD_DOWN
		} else {
			THRESHOLD_UP
		};
		let elapsed = (now_ms - last).clamp(0.0, 100.0);
		self.threshold_ms += k * (trend.abs() - self.threshold_ms) * elapsed;
		self.threshold_ms = self.threshold_ms.clamp(THRESHOLD_MIN, THRESHOLD_MAX);
	}
}

/// Turns arrival reports into [`Observation`]s.
pub(crate) struct Estimator {
	send_clock: Clock,
	arrival_clock: Clock,
	/// The group being filled: its datagrams may come in two reports.
	open: Option<Group>,
	/// The last finished group.
	last: Option<Group>,
	/// The usual size of a group, in bytes.
	typical_bytes: f64,
	trend: Trendline,
	detector: Detector,
	usage: Usage,
	/// Received bytes by arrival time, and all reported bytes by send time.
	received: VecDeque<(i64, u32)>,
	sent: VecDeque<(i64, u32)>,
	/// Where the next report should start.
	next_id: Option<u16>,
	/// The sequence number of the next report.
	next_sequence: Option<u32>,
	/// Arrival times that lost reports covered (start, end).
	unreported: VecDeque<(i64, i64)>,
	/// The last arrival reported.
	last_arrival: Option<i64>,
	/// Send times that lost reports covered (start, end).
	unreported_sends: VecDeque<(i64, i64)>,
	/// The last send time reported.
	last_send: Option<i64>,
}

impl Estimator {
	pub fn new() -> Self {
		Self {
			send_clock: Clock::default(),
			arrival_clock: Clock::default(),
			open: None,
			last: None,
			typical_bytes: 0.0,
			trend: Trendline::new(),
			detector: Detector::new(),
			usage: Usage::Normal,
			received: VecDeque::new(),
			sent: VecDeque::new(),
			next_id: None,
			next_sequence: None,
			unreported: VecDeque::new(),
			last_arrival: None,
			unreported_sends: VecDeque::new(),
			last_send: None,
		}
	}

	/// Starts the delay measurement again (after a stall or a new numbering).
	fn restart(&mut self) {
		self.send_clock.reset();
		self.arrival_clock.reset();
		self.open = None;
		self.last = None;
		self.trend = Trendline::new();
		self.received.clear();
		self.sent.clear();
		self.unreported.clear();
		self.last_arrival = None;
		self.unreported_sends.clear();
		self.last_send = None;
	}

	pub fn observe(&mut self, report: &ArrivalReport, log: &SendLog) -> Observation {
		let stride = usize::from(report.stride);
		let mut lost = 0usize;
		let mut total = report.offsets.len();
		let mut outage = false;

		// Reports lost on the way: what arrived in their time is unknown, so that time does not
		// count in the received rate, or the video in it would count as missing.
		let lost_reports = self.next_sequence.is_some_and(|expected| report.sequence != expected);
		if lost_reports {
			tracing::debug!(
				"Arrival reports were lost: report {} came after {:?}.",
				report.sequence,
				self.next_sequence.map(|next| next.wrapping_sub(1))
			);
		}
		self.next_sequence = Some(report.sequence.wrapping_add(1));
		let mut first_arrival: Option<i64> = None;
		let mut last_arrival: Option<i64> = None;
		let mut first_send: Option<i64> = None;
		let mut last_send: Option<i64> = None;

		// Ids that the client skipped: a short skip is loss, a long one a stall.
		if let Some(expected) = self.next_id.filter(|_| report.flags & FLAG_SKIPPED != 0) {
			let gap = usize::from(report.base.wrapping_sub(expected));
			if gap < MAX_GAP_REPORTS * MAX_ENTRIES * stride {
				lost += gap / stride;
				total += gap / stride;
				outage = true;
			} else {
				self.restart();
			}
		}
		self.next_id = Some(report.next_id());

		// Runs of lost packets, by send time.
		let mut run_start: Option<u32> = None;
		let mut run_lost = 0usize;
		let mut spread_lost = 0usize;
		let mut close_run = |run_start: &mut Option<u32>, run_lost: &mut usize, end: u32, outage: &mut bool| {
			if let Some(start) = run_start.take() {
				let length = Duration::from_micros(u64::from(end.wrapping_sub(start)));
				if length >= OUTAGE_RUN {
					*outage = true;
				} else {
					spread_lost += *run_lost;
				}
			}
			*run_lost = 0;
		};

		for (id, arrival) in report.entries() {
			let sent_at = log.sent_at(id);
			let bytes: u32 = (0..report.stride).map(|i| log.size(id.wrapping_add(i))).sum();
			let burst = log.burst(id);
			let send_us = self.send_clock.at(sent_at);
			self.sent.push_back((send_us, bytes));
			first_send = Some(first_send.map_or(send_us, |first| first.min(send_us)));
			last_send = Some(last_send.map_or(send_us, |last| last.max(send_us)));
			match arrival {
				Arrival::Lost => {
					lost += 1;
					run_start.get_or_insert(sent_at);
					run_lost += 1;
					self.group(burst, send_us, None, true, bytes);
				},
				Arrival::At(at) => {
					close_run(&mut run_start, &mut run_lost, sent_at, &mut outage);
					let arrival_us = self.arrival_clock.at(at);
					self.received.push_back((arrival_us, bytes));
					first_arrival = Some(first_arrival.map_or(arrival_us, |first| first.min(arrival_us)));
					last_arrival = Some(last_arrival.map_or(arrival_us, |last| last.max(arrival_us)));
					self.group(burst, send_us, Some(arrival_us), true, bytes);
				},
				Arrival::Late => {
					close_run(&mut run_start, &mut run_lost, sent_at, &mut outage);
					self.group(burst, send_us, None, false, bytes);
				},
			}
		}
		// A run at the report's end: its length is known up to the last lost packet.
		if let Some(start) = run_start {
			let last_sent = report
				.entries()
				.filter(|(_, arrival)| *arrival == Arrival::Lost)
				.last()
				.map_or(start, |(id, _)| log.sent_at(id));
			close_run(&mut run_start, &mut run_lost, last_sent, &mut outage);
		}

		if lost_reports {
			if let (Some(start), Some(end)) = (self.last_arrival, first_arrival)
				&& end > start
			{
				self.unreported.push_back((start, end));
			}
			if let (Some(start), Some(end)) = (self.last_send, first_send)
				&& end > start
			{
				self.unreported_sends.push_back((start, end));
			}
		}
		if last_arrival.is_some() {
			self.last_arrival = last_arrival;
		}
		if last_send.is_some() {
			self.last_send = last_send;
		}

		let loss = lost as f64 / total.max(1) as f64;
		let spread_loss = spread_lost as f64 / total.max(1) as f64;
		Observation {
			usage: self.usage,
			loss,
			spread_loss,
			spread_lost,
			counted: total,
			outage,
			received_bps: rate(&mut self.received, &mut self.unreported, RATE_WINDOW, SENT_WINDOW),
			sent_bps: rate(&mut self.sent, &mut self.unreported_sends, RATE_WINDOW, SENT_WINDOW),
			sent_long_bps: rate(&mut self.sent, &mut self.unreported_sends, SENT_WINDOW, SENT_WINDOW),
		}
	}

	/// A datagram of `bytes` of the group `burst`, sent at `send_us`, arrived at `arrival_us`
	/// (`None`: it did not, or `valid` is false: it arrived at an unknown time).
	fn group(&mut self, burst: u32, send_us: i64, arrival_us: Option<i64>, valid: bool, bytes: u32) {
		if self.open.is_some_and(|open| open.burst != burst)
			&& let Some(finished) = self.open.take()
		{
			self.finish(finished);
		}
		let open = self.open.get_or_insert(Group {
			burst,
			send_us,
			arrival_us: None,
			valid: true,
			bytes: 0,
		});
		open.bytes += u64::from(bytes);
		open.valid &= valid;
		if let Some(arrival) = arrival_us
			&& open.arrival_us.is_none_or(|last| arrival >= last)
		{
			open.arrival_us = Some(arrival);
			open.send_us = send_us;
		}
	}

	fn finish(&mut self, group: Group) {
		if group.arrival_us.is_none() {
			// Nothing of it arrived: the next group is compared with the one before.
			return;
		}
		let burst = self.typical_bytes > 0.0 && group.bytes as f64 > BURST * self.typical_bytes;
		if burst || !group.valid {
			self.last = None;
			return;
		}
		self.typical_bytes = if self.typical_bytes == 0.0 {
			group.bytes as f64
		} else {
			0.9 * self.typical_bytes + 0.1 * group.bytes as f64
		};
		let Some(previous) = self.last.replace(group) else {
			return;
		};
		let (Some(arrival), Some(previous_arrival)) = (group.arrival_us, previous.arrival_us) else {
			return;
		};
		let send_delta = group.send_us - previous.send_us;
		if send_delta <= 0 {
			return;
		}
		let variation_ms = ((arrival - previous_arrival) - send_delta) as f64 / 1000.0;
		let arrival_ms = arrival as f64 / 1000.0;
		if let Some(trend) = self.trend.update(arrival_ms, variation_ms) {
			self.usage = self.detector.detect(trend, send_delta as f64 / 1000.0, arrival_ms);
		}
	}
}

/// The rate of the last `window` of `samples` (time, bytes), in bit/s; older samples than `keep`
/// are dropped. `None` before the samples span half the window.
/// The rate of `samples` over the last `window` of their times, without the time that lost
/// reports covered (`unreported`). Samples and gaps older than `keep` go.
fn rate(
	samples: &mut VecDeque<(i64, u32)>,
	unreported: &mut VecDeque<(i64, i64)>,
	window: Duration,
	keep: Duration,
) -> Option<f64> {
	let newest = samples.iter().map(|(at, _)| *at).max()?;
	let keep_us = keep.as_micros() as i64;
	while samples.front().is_some_and(|(at, _)| newest - at > keep_us) {
		samples.pop_front();
	}
	while unreported.front().is_some_and(|(_, end)| newest - end > keep_us) {
		unreported.pop_front();
	}
	let oldest = samples.iter().map(|(at, _)| *at).min()?;
	let window_us = window.as_micros() as i64;
	let span = (newest - oldest).min(window_us);
	let start = newest - span;
	let missing: i64 = unreported
		.iter()
		.map(|(from, to)| ((*to).min(newest) - (*from).max(start)).max(0))
		.sum();
	let covered = span - missing;
	if covered < window_us / 2 {
		return None;
	}
	let bytes: u64 = samples
		.iter()
		.filter(|(at, _)| *at >= start)
		.map(|(_, bytes)| u64::from(*bytes))
		.sum();
	Some(bytes as f64 * 8.0 * 1_000_000.0 / covered as f64)
}
