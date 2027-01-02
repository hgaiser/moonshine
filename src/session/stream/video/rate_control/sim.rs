//! A simulated path for the rate controller's tests.
//!
//! The sender sends each frame as one burst with one send time, as Moonshine does. The burst
//! leaves the network card at 1 Gb/s and queues at a bottleneck, which may drop it (full queue,
//! random loss, blackouts). The client reports arrivals as a Nightjar client does: a report every
//! 50 ms of arrivals, offsets from the report's first arrival capped at [`MAX_OFFSET`], and a
//! skip flag when more ids were lost than a report holds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::*;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::congestion::{FLAG_SKIPPED, MAX_ENTRIES, MAX_OFFSET, NOT_RECEIVED, TICK_US};
use crate::session::stream::video::loss_pace::LossPace;
use crate::session::stream::video::pacing::Pacer;
use crate::session::stream::video::pipeline::MAX_FRAMES_IN_FLIGHT;

const FPS: f64 = 60.0;
const DATAGRAM: usize = 1440;
const PAYLOAD: usize = 1392;
const NIC_BPS: f64 = 1e9;
const REPORT_INTERVAL: f64 = 0.050;
const FEEDBACK_DELAY: f64 = 0.001;
/// How long other traffic on the way keeps its effect, in seconds.
const HELD: f64 = 0.005;

/// What the screen shows.
#[derive(Clone, Copy)]
pub(super) enum Content {
	/// Frames that fill the encoder's bitrate (±20%), with a key frame of this many average
	/// frames every `key_every` seconds (0: none after the first).
	Motion { key_size: f64, key_every: f64 },
	/// A quiet screen: frames of this many bit/s, whatever the encoder allows.
	Quiet(f64),
	/// Motion that the encoder cannot bring below this many bit/s, as in a game in 4K.
	Heavy(f64),
}

pub(super) struct Path {
	pub capacity_bps: f64,
	pub queue_limit: f64,
	pub propagation: f64,
	pub random_loss: f64,
	/// The share of arrival reports lost on the way back.
	pub report_loss: f64,
	/// Start and length of each blackout, in seconds.
	pub blackouts: Vec<(f64, f64)>,
	/// From this time on, this capacity.
	pub capacity_changes: Vec<(f64, f64)>,
	/// Times without frames (start, length).
	pub pauses: Vec<(f64, f64)>,
	/// Other traffic on the way holds the packets back for up to this long, in seconds.
	pub jitter: f64,
	/// From this time on, the client loses a frame now and then, so that the host slows the
	/// packets down (see `loss_pace`).
	pub lost_frames_from: Option<f64>,
}

impl Path {
	pub fn lan() -> Self {
		Self {
			capacity_bps: 1e9,
			queue_limit: 0.2,
			propagation: 0.0005,
			random_loss: 0.0,
			report_loss: 0.0,
			blackouts: Vec::new(),
			capacity_changes: Vec::new(),
			pauses: Vec::new(),
			jitter: 0.0,
			lost_frames_from: None,
		}
	}

	pub fn bottleneck(capacity_bps: f64) -> Self {
		Self {
			capacity_bps,
			propagation: 0.005,
			..Self::lan()
		}
	}

	fn capacity(&self, t: f64) -> f64 {
		self.capacity_changes
			.iter()
			.rfind(|(at, _)| *at <= t)
			.map_or(self.capacity_bps, |(_, capacity)| *capacity)
	}

	fn within(windows: &[(f64, f64)], t: f64) -> bool {
		windows.iter().any(|(start, length)| t >= *start && t < start + length)
	}
}

/// One frame's record.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
	pub t: f64,
	pub encoder_bps: u32,
	pub fec_percent: u8,
	pub audio_repeats: bool,
	/// The queue delay of the frame's last datagram, in seconds.
	pub queue: f64,
	/// The frame was not encoded, as too many others waited for the sender.
	pub dropped: bool,
}

/// The client's report builder.
struct Tally {
	base: Option<u16>,
	slots: Vec<Option<f64>>,
	opened: f64,
	flags: u8,
	sequence: u32,
}

impl Tally {
	fn packet(&mut self, id: u16, at: f64, reports: &mut Vec<(f64, ArrivalReport)>) {
		let Some(base) = self.base else {
			self.open(id, at, 0);
			self.slots[0] = Some(at);
			return;
		};
		let ahead = usize::from(id.wrapping_sub(base));
		if ahead >= 0x8000 {
			return;
		}
		if ahead < MAX_ENTRIES {
			if self.slots.len() <= ahead {
				self.slots.resize(ahead + 1, None);
			}
			self.slots[ahead] = Some(at);
		} else {
			let next = self.flush(at, reports);
			let gap = usize::from(id.wrapping_sub(next));
			if gap < MAX_ENTRIES {
				self.open(next, at, 0);
				self.slots.resize(gap + 1, None);
				self.slots[gap] = Some(at);
			} else {
				self.open(id, at, FLAG_SKIPPED);
				self.slots[0] = Some(at);
			}
			return;
		}
		if at - self.opened >= REPORT_INTERVAL {
			let next = self.flush(at, reports);
			self.open(next, at, 0);
		}
	}

	fn open(&mut self, base: u16, at: f64, flags: u8) {
		self.base = Some(base);
		self.slots = vec![None];
		self.opened = at;
		self.flags |= flags;
	}

	/// Sends the open report; the id where the next one starts.
	fn flush(&mut self, at: f64, reports: &mut Vec<(f64, ArrivalReport)>) -> u16 {
		let base = self.base.unwrap_or(0);
		let first = self.slots.iter().flatten().copied().fold(f64::MAX, f64::min);
		let offsets: Vec<u16> = self
			.slots
			.iter()
			.map(|slot| match slot {
				None => NOT_RECEIVED,
				Some(arrival) => {
					(((arrival - first) * 1e6) as u64 / u64::from(TICK_US)).min(u64::from(MAX_OFFSET)) as u16
				},
			})
			.collect();
		let report = ArrivalReport {
			flags: std::mem::take(&mut self.flags),
			base,
			stride: 1,
			sequence: self.sequence,
			base_arrival: (first * 1e6) as u32,
			late: 0,
			offsets,
		};
		self.sequence += 1;
		let next = report.next_id();
		reports.push((at + FEEDBACK_DELAY, report));
		next
	}
}

/// Runs a stream over `path` for `seconds`. `steer` may change the controller during the run.
pub(super) fn run(
	config: RateConfig,
	path: &Path,
	content: impl Fn(f64) -> Content,
	seconds: f64,
	mut steer: impl FnMut(f64, &mut RateController, Instant),
) -> Vec<Sample> {
	let start = Instant::now();
	let at = |t: f64| start + Duration::from_secs_f64(t);
	let log = SendLog::starting_at(start);
	let mut controller = RateController::new(config, start);
	let mut seed = 0x9e37_79b9_7f4a_7c15u64;
	let mut random = move || {
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		(seed >> 11) as f64 / (1u64 << 53) as f64
	};

	let mut next_id = 0u16;
	let mut bottleneck_free = 0.0f64;
	// Arrivals in time order: the bottleneck is first in, first out.
	let mut arrivals: VecDeque<(f64, u16)> = VecDeque::new();
	let mut tally = Tally {
		base: None,
		slots: Vec::new(),
		opened: 0.0,
		flags: 0,
		sequence: 0,
	};
	let mut reports: Vec<(f64, ArrivalReport)> = Vec::new();
	let (mut fec_data, mut fec_parity, mut fec_missing) = (0u32, 0u32, 0u32);
	let mut next_fec_report = 1.0;
	let mut last_key = f64::MIN;
	let mut samples = Vec::new();

	// The packets that the host holds back after lost frames.
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_io()
		.build()
		.expect("a runtime for the pacer's timer");
	let _runtime = runtime.enter();
	let mut pacer = Pacer::new(None, true);
	let mut loss_pace = LossPace::default();
	let mut lost_frame = 0;
	let mut next_lost_frame = path.lost_frames_from;
	// When each frame that waits for the sender leaves.
	let mut waiting: VecDeque<f64> = VecDeque::new();
	let mut sender_free = 0.0f64;
	// The delay that other traffic adds, and until when.
	let (mut held, mut held_until) = (0.0, 0.0);
	let mut last_arrival = 0.0f64;

	let frames = (seconds * FPS) as usize;
	for frame in 0..frames {
		let t = frame as f64 / FPS;

		// The feedback that reached the host by now.
		while arrivals.front().is_some_and(|(arrival, _)| *arrival <= t) {
			let (arrival, id) = arrivals.pop_front().expect("an arrival");
			tally.packet(id, arrival, &mut reports);
		}
		reports.sort_by(|a, b| a.0.total_cmp(&b.0));
		while reports.first().is_some_and(|(delivered, _)| *delivered <= t) {
			let (delivered, report) = reports.remove(0);
			if random() < path.report_loss {
				continue;
			}
			let parsed = ArrivalReport::parse(&report.encode()).expect("a valid report");
			controller.arrivals(&parsed, &log, at(delivered));
		}
		if t >= next_fec_report {
			next_fec_report += 1.0;
			let report = FecReport {
				data_shards: fec_data,
				parity_shards: fec_parity,
				missing_shards: fec_missing,
				unrecovered_blocks: 0,
			};
			if fec_data > 0 {
				controller.fec_report(&report, at(t));
			}
			(fec_data, fec_parity, fec_missing) = (0, 0, 0);
		}
		steer(t, &mut controller, at(t));
		if next_lost_frame.is_some_and(|next| t >= next) {
			// Three to start the pace; then fewer, but often enough to keep it.
			for _ in 0..if lost_frame == 0 { 3 } else { 1 } {
				lost_frame += 1;
				loss_pace
					.report(&lost_frame_report(lost_frame), at(t))
					.expect("a valid report");
			}
			next_lost_frame = Some(t + 20.0);
		}
		let pace = loss_pace.pace(controller.stream_kbps(), at(t));

		let plan = controller.plan();
		if Path::within(&path.pauses, t) {
			continue;
		}
		while waiting.front().is_some_and(|leaves| *leaves <= t) {
			waiting.pop_front();
		}
		if waiting.len() >= MAX_FRAMES_IN_FLIGHT {
			samples.push(Sample {
				t,
				encoder_bps: plan.encoder_bps,
				fec_percent: plan.fec_percent,
				audio_repeats: plan.audio_repeats,
				queue: 0.0,
				dropped: true,
			});
			continue;
		}
		let average_bits = f64::from(plan.encoder_bps) / FPS;
		let bits = match content(t) {
			Content::Motion { key_size, key_every } => {
				let key = frame == 0 || (key_every > 0.0 && t - last_key >= key_every);
				if key {
					last_key = t;
					average_bits * key_size
				} else {
					average_bits * (0.8 + 0.4 * random())
				}
			},
			Content::Quiet(bps) => (bps / FPS).min(average_bits),
			Content::Heavy(least) => (average_bits * (0.8 + 0.4 * random())).max(least / FPS),
		};
		let data = ((bits / 8.0) as usize).div_ceil(PAYLOAD).max(1);
		let parity = (data * usize::from(plan.fec_percent)).div_ceil(100);
		let capacity = path.capacity(t);
		let mut queue = 0.0;
		let group = pacer.group(DATAGRAM, pace, 0);
		let first_leaves = t.max(sender_free);
		waiting.push_back(first_leaves);
		let mut leaves = first_leaves;
		for index in 0..data + parity {
			let id = next_id;
			next_id = next_id.wrapping_add(1);
			let mut in_burst = index;
			if let Some(group) = group {
				in_burst = index % group;
				if in_burst == 0 {
					let size = group.min(data + parity - index);
					leaves = (pacer.reserve(size, DATAGRAM, at(leaves)) - start).as_secs_f64();
				}
				sender_free = leaves;
			}
			log.record(id, DATAGRAM, at(leaves), at(first_leaves));
			let at_bottleneck = leaves + (in_burst + 1) as f64 * DATAGRAM as f64 * 8.0 / NIC_BPS;
			let departure = at_bottleneck.max(bottleneck_free) + DATAGRAM as f64 * 8.0 / capacity;
			let delay = departure - at_bottleneck;
			let lost =
				delay > path.queue_limit || Path::within(&path.blackouts, at_bottleneck) || random() < path.random_loss;
			if index < data {
				fec_data += 1;
			} else {
				fec_parity += 1;
			}
			if delay <= path.queue_limit {
				bottleneck_free = departure;
				queue = delay;
			}
			if lost {
				fec_missing += 1;
			} else {
				if departure >= held_until {
					held = path.jitter * if path.jitter > 0.0 { random() } else { 0.0 };
					held_until = departure + HELD;
				}
				// Packets do not overtake each other.
				last_arrival = last_arrival.max(departure + path.propagation + held);
				arrivals.push_back((last_arrival, id));
			}
		}
		samples.push(Sample {
			t,
			encoder_bps: plan.encoder_bps,
			fec_percent: plan.fec_percent,
			audio_repeats: plan.audio_repeats,
			queue,
			dropped: false,
		});
	}
	samples
}

/// A client's report of a frame that it lost (0x5502).
fn lost_frame_report(frame: u32) -> Vec<u8> {
	let mut body = frame.to_be_bytes().to_vec();
	for value in [900u16, 850, 30, 100, 20, 60, 10] {
		body.extend_from_slice(&value.to_be_bytes());
	}
	body.extend_from_slice(&[20, 0, 1]);
	body
}

/// A Moonlight-style launch: the client's bitrate holds the video, its FEC and the audio.
pub(super) fn budget(ceiling_kbps: u32) -> Budget {
	let audio_bps = 128_000;
	Budget {
		launch_kbps: ceiling_kbps,
		max: MaxBitrate::new(VideoFormat::Hevc, ceiling_kbps, None),
		host_fec_percent: 10,
		audio_bps: Some(audio_bps),
		launch_fec_percent: 10,
	}
}

pub(super) fn config(ceiling_kbps: u32) -> RateConfig {
	RateConfig {
		budget: budget(ceiling_kbps),
		fec: FecPolicy::Fixed(10),
		adaptive: true,
		audio_repeat_bps: None,
	}
}

fn motion(_: f64) -> Content {
	Content::Motion {
		key_size: 8.0,
		key_every: 0.0,
	}
}

fn no_steer(_: f64, _: &mut RateController, _: Instant) {}

fn between(samples: &[Sample], from: f64, to: f64) -> impl Iterator<Item = &Sample> {
	samples.iter().filter(move |s| s.t >= from && s.t < to)
}

/// The encoder's bitrate for a client bitrate of `kbps` in a launch at `launch` kb/s.
fn ceiling_of(launch: u32, kbps: u32) -> u32 {
	budget(launch).encoder_bps(kbps, 10) as u32 / 1000
}

/// The encoder's bitrate at the ceiling, in kb/s.
fn ceiling(kbps: u32) -> u32 {
	ceiling_of(kbps, kbps)
}

fn min_kbps(samples: &[Sample], from: f64, to: f64) -> u32 {
	between(samples, from, to)
		.map(|s| s.encoder_bps / 1000)
		.min()
		.unwrap_or(0)
}

fn max_kbps(samples: &[Sample], from: f64, to: f64) -> u32 {
	between(samples, from, to)
		.map(|s| s.encoder_bps / 1000)
		.max()
		.unwrap_or(0)
}

#[test]
fn a_clean_lan_stays_at_the_ceiling() {
	let samples = run(config(50_000), &Path::lan(), motion, 20.0, no_steer);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), ceiling(50_000));
}

#[test]
fn a_pause_without_frames_lowers_nothing() {
	let mut path = Path::lan();
	path.pauses = vec![(5.0, 0.6), (9.0, 1.5)];
	let samples = run(config(50_000), &path, motion, 15.0, no_steer);
	assert_eq!(min_kbps(&samples, 0.0, 15.0), ceiling(50_000));
}

#[test]
fn a_short_blackout_lowers_nothing() {
	let mut path = Path::bottleneck(100e6);
	path.blackouts = vec![(5.0, 0.3)];
	let samples = run(config(50_000), &path, motion, 12.0, no_steer);
	assert_eq!(min_kbps(&samples, 0.0, 12.0), ceiling(50_000));
}

#[test]
fn a_key_frame_on_a_bottleneck_lowers_nothing() {
	let path = Path::bottleneck(20e6);
	let content = |_: f64| Content::Motion {
		key_size: 8.0,
		key_every: 4.0,
	};
	let samples = run(config(15_000), &path, content, 20.0, no_steer);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), ceiling(15_000));
}

#[test]
fn a_bottleneck_settles_below_its_capacity_with_a_short_queue() {
	let path = Path::bottleneck(20e6);
	let samples = run(config(50_000), &path, motion, 40.0, no_steer);
	let low = min_kbps(&samples, 20.0, 40.0);
	let high = max_kbps(&samples, 20.0, 40.0);
	// The encoder's share of 20 Mb/s with 10% FEC is about 17.6 Mb/s.
	assert!(low >= 12_000, "too low: {low} kb/s");
	assert!(high <= 18_500, "too high: {high} kb/s");
	let queue = between(&samples, 20.0, 40.0).map(|s| s.queue).fold(0.0, f64::max);
	assert!(queue < 0.060, "the queue reached {:.0} ms", queue * 1000.0);
	let mean = between(&samples, 20.0, 40.0).map(|s| s.queue).sum::<f64>() / (20.0 * FPS);
	assert!(mean < 0.030, "the mean queue is {:.0} ms", mean * 1000.0);
}

#[test]
fn random_loss_raises_fec_and_keeps_the_bitrate() {
	let mut path = Path::bottleneck(100e6);
	path.random_loss = 0.03;
	let mut config = config(30_000);
	config.fec = FecPolicy::Auto(10);
	let samples = run(config, &path, motion, 20.0, no_steer);
	let fec = between(&samples, 10.0, 20.0).map(|s| s.fec_percent).min().unwrap();
	assert!(fec > 10, "FEC is {fec}%");
	// More parity takes its room from the data: the wire rate stays at the client's.
	let wire = budget(30_000).wire_bps(30_000);
	for sample in between(&samples, 0.0, 20.0) {
		let sample_wire = f64::from(sample.encoder_bps) * (1.0 + f64::from(sample.fec_percent) / 100.0) / PAYLOAD_SHARE;
		assert!(sample_wire <= wire * 1.001, "{sample:?}");
		assert!(sample_wire >= wire * 0.9, "the bitrate fell: {sample:?}");
	}
}

#[test]
fn a_capacity_drop_lowers_the_bitrate_within_a_second() {
	let mut path = Path::bottleneck(60e6);
	path.capacity_changes = vec![(10.0, 10e6)];
	let samples = run(config(40_000), &path, motion, 15.0, no_steer);
	assert!(min_kbps(&samples, 5.0, 10.0) >= ceiling(40_000) - 1_000);
	let after = max_kbps(&samples, 11.0, 15.0);
	assert!(after <= 10_000, "still at {after} kb/s");
}

#[test]
fn lost_reports_do_not_hide_what_arrived() {
	// Half the reports are lost: what arrived in their time is unknown, not lost.
	let mut path = Path::bottleneck(60e6);
	path.capacity_changes = vec![(10.0, 10e6)];
	path.report_loss = 0.5;
	let samples = run(config(40_000), &path, motion, 25.0, no_steer);
	let low = min_kbps(&samples, 12.0, 25.0);
	assert!(low >= 4_000, "down to {low} kb/s on a 10 Mb/s path");
	let after = max_kbps(&samples, 11.0, 25.0);
	assert!(after <= 10_000, "still at {after} kb/s");
}

#[test]
fn a_quiet_screen_at_the_ceiling_keeps_the_ceiling() {
	let content = |t: f64| {
		if t < 30.0 { Content::Quiet(2e6) } else { motion(t) }
	};
	let samples = run(config(50_000), &Path::lan(), content, 35.0, no_steer);
	assert_eq!(min_kbps(&samples, 0.0, 35.0), ceiling(50_000));
}

#[test]
fn a_quiet_screen_after_a_decrease_does_not_raise_the_estimate_far() {
	let mut path = Path::bottleneck(10e6);
	path.capacity_changes = vec![(10.0, 1e9)];
	let content = |t: f64| if t < 10.0 { motion(t) } else { Content::Quiet(2e6) };
	let samples = run(config(50_000), &path, content, 40.0, no_steer);
	assert!(max_kbps(&samples, 5.0, 10.0) < ceiling(50_000));
	let late = max_kbps(&samples, 30.0, 40.0);
	assert!(late <= 10_000, "the estimate rose to {late} kb/s");
}

#[test]
fn a_client_bitrate_stops_the_lowering() {
	let path = Path::bottleneck(10e6);
	let samples = run(config(30_000), &path, motion, 20.0, |t, controller, now| {
		if (t - 1.0).abs() < 0.5 / FPS {
			controller.client_bitrate(25_000, now);
		}
	});
	assert_eq!(min_kbps(&samples, 1.1, 20.0), ceiling_of(30_000, 25_000));
}

#[test]
fn audio_repeats_go_off_at_the_floor() {
	let mut path = Path::bottleneck(1.2e6);
	path.random_loss = 0.02;
	let mut config = config(20_000);
	config.audio_repeat_bps = Some(1_600_000);
	let samples = run(config, &path, motion, 20.0, no_steer);
	assert!(
		between(&samples, 0.0, 3.0).any(|s| s.audio_repeats),
		"repeats never came on"
	);
	assert!(between(&samples, 15.0, 20.0).all(|s| !s.audio_repeats));
	let floor = (FLOOR_BPS * PAYLOAD_SHARE / 1.1) as u32 / 1000;
	assert!(min_kbps(&samples, 0.0, 20.0) >= floor);
}

#[test]
fn a_query_gives_the_bitrate_in_the_clients_unit() {
	let budget = Budget {
		launch_kbps: 20_000,
		max: MaxBitrate::new(VideoFormat::Hevc, 20_000, None),
		host_fec_percent: 20,
		audio_bps: Some(128_000),
		launch_fec_percent: 20,
	};
	let mut controller = RateController::new(
		RateConfig {
			budget,
			fec: FecPolicy::Fixed(20),
			adaptive: true,
			audio_repeat_bps: None,
		},
		Instant::now(),
	);
	assert_eq!(controller.stream_kbps(), 20_000);
	let answer = controller.client_bitrate(10_000, Instant::now());
	assert_eq!(answer.kbps, 10_000);
	assert_eq!(controller.stream_kbps(), 10_000);
	assert_eq!(answer.plan.encoder_bps as f64, budget.encoder_bps(10_000, 20));
}

#[test]
fn a_stream_below_its_ceiling_drains_a_full_queue() {
	// The screen gives 17 Mb/s of a 50 Mb/s ceiling; the path takes 10 Mb/s.
	let mut path = Path::bottleneck(10e6);
	path.queue_limit = 0.17;
	let content = |_: f64| Content::Quiet(17e6);
	let samples = run(config(50_000), &path, content, 30.0, no_steer);
	let mean = between(&samples, 10.0, 30.0).map(|s| s.queue).sum::<f64>() / (20.0 * FPS);
	assert!(mean < 0.050, "the mean queue is {:.0} ms", mean * 1000.0);
	assert!(max_kbps(&samples, 10.0, 30.0) <= 10_000);
}

#[test]
fn a_dip_on_a_quiet_screen_does_not_hold_back_a_game_after_it() {
	// A quiet desktop at 2 Mb/s; for a second the path takes less than that; then a game.
	let mut path = Path::lan();
	path.capacity_changes = vec![(10.0, 1.5e6), (11.0, 1e9)];
	let content = |t: f64| if t < 20.0 { Content::Quiet(2e6) } else { motion(t) };
	let samples = run(config(50_000), &path, content, 45.0, no_steer);
	let back = samples
		.iter()
		.find(|s| s.t >= 20.0 && s.encoder_bps / 1000 >= ceiling(50_000) * 95 / 100)
		.map(|s| s.t - 20.0);
	assert!(
		back.is_some_and(|seconds| seconds <= 12.0),
		"back at the ceiling after {back:?} s"
	);
}

#[test]
fn the_wire_rate_stays_when_fec_changes() {
	let budget = budget(50_000);
	let wire = budget.wire_bps(50_000);
	// At the launch share the encoder gets the launch's bitrate.
	let launch = video_bitrate_within(50_000_000, 10, 128_000) as f64;
	assert!((budget.encoder_bps(50_000, 10) - launch).abs() < 1.0);
	// More parity: less data, the same wire rate.
	let encoder = budget.encoder_bps(50_000, 50);
	assert!((encoder * 1.5 / PAYLOAD_SHARE - wire).abs() < 1.0);
	// Less parity: never more than the launch's bitrate.
	assert_eq!(budget.encoder_bps(50_000, 0), launch);
	// A lower client bitrate: a lower wire rate.
	assert!(budget.wire_bps(25_000) < wire * 0.51);
}

#[test]
fn a_raised_bitrate_gives_the_encoder_what_a_launch_at_it_would() {
	// The client asked for less FEC than the host's share, which the launch left room for.
	let launch = |kbps| Budget {
		host_fec_percent: 20,
		..budget(kbps)
	};
	let raised = launch(20_000);
	for fec_percent in [0, 10, 50] {
		let same = launch(34_000).encoder_bps(34_000, fec_percent);
		assert!((raised.encoder_bps(34_000, fec_percent) - same).abs() < 1.0);
		assert!(raised.encoder_bps(raised.max.kbps, fec_percent) <= raised.peak_encoder_bps() as f64);
	}
	let mut controller = RateController::new(
		RateConfig {
			budget: raised,
			..config(20_000)
		},
		Instant::now(),
	);
	let answer = controller.client_bitrate(34_000, Instant::now());
	assert_eq!((answer.kbps, answer.outcome), (34_000, Outcome::APPLIED));
	assert_eq!(controller.stream_kbps(), 34_000);
}

#[test]
fn more_parity_on_a_path_at_the_ceiling_keeps_the_bitrate() {
	let start = Instant::now();
	let mut cfg = config(50_000);
	cfg.budget.host_fec_percent = 20;
	cfg.budget.launch_fec_percent = 20;
	cfg.fec = FecPolicy::Auto(20);
	let mut controller = RateController::new(cfg, start);
	let launch_encoder = controller.plan().encoder_bps;

	// A clean interval after the hold drops auto FEC from 20 % to 5 %, lowering ceiling_bps.
	let clean = FecReport {
		data_shards: 9500,
		parity_shards: 0,
		missing_shards: 0,
		unrecovered_blocks: 0,
	};
	controller.fec_report(&clean, start + Duration::from_secs(6));
	assert_eq!(controller.plan().fec_percent, 5);
	// Arrival reports clamp the estimate at the 5 % ceiling.
	controller.estimate_bps = Some(controller.ceiling_bps());

	// Raising FEC to 15 % (still within the 20 % launch budget) keeps the launch encoder bitrate.
	let burst = FecReport {
		data_shards: 2370,
		parity_shards: 4,
		missing_shards: 10,
		unrecovered_blocks: 1,
	};
	controller.fec_report(&burst, start + Duration::from_secs(10));
	assert_eq!(controller.plan().fec_percent, 15);
	assert_eq!(controller.plan().link, LinkState::Full);
	assert_eq!(controller.plan().encoder_bps, launch_encoder);

	// Raising FEC above the 20 % launch share (to 25 %) trims the encoder only to fit the launch wire rate.
	controller.fec_report(&burst, start + Duration::from_secs(11));
	assert_eq!(controller.plan().fec_percent, 25);
	assert_eq!(controller.plan().link, LinkState::Full);
	let expected = f64::from(launch_encoder) * 1.20 / 1.25;
	assert!((f64::from(controller.plan().encoder_bps) - expected).abs() < 2.0);

	// On a limited path, more parity does not lift the estimate to the ceiling.
	controller.estimate_bps = Some(controller.ceiling_bps() * 0.6);
	controller.fec_report(&burst, start + Duration::from_secs(12));
	assert_eq!(controller.plan().fec_percent, 35);
	assert_eq!(controller.plan().link, LinkState::Limited);
}

#[test]
fn a_decrease_always_lowers_the_estimate() {
	let observation = |received_bps: Option<f64>, sent_bps: Option<f64>| Observation {
		usage: Usage::Overuse,
		loss: 0.0,
		spread_loss: 0.0,
		spread_lost: 0,
		counted: 100,
		outage: false,
		received_bps,
		sent_bps,
		sent_long_bps: sent_bps,
	};
	let estimate = 20e6;
	// A backlog drains: more sent than the estimate, and what arrived unknown or high.
	for (received, sent) in [
		(None, Some(30e6)),
		(Some(25e6), Some(30e6)),
		(None, None),
		(Some(5e6), Some(30e6)),
	] {
		let (target, _) = decrease_target(&observation(received, sent), estimate, DECREASE * estimate);
		assert!(target <= DECREASE * estimate + 1.0, "{received:?} {sent:?}: {target}");
	}
	// A quiet stream with little loss keeps most of its estimate, but still lowers it.
	let (target, _) = decrease_target(&observation(None, Some(1e6)), estimate, 0.95 * estimate);
	assert_eq!(target, 0.95 * estimate);
}

/// A path to another site: 100 Mb/s, 14 ms, with other traffic on it.
fn another_site(jitter: f64, lost_frames_from: Option<f64>) -> Path {
	Path {
		propagation: 0.014,
		jitter,
		lost_frames_from,
		..Path::bottleneck(100e6)
	}
}

#[test]
fn slower_packets_on_a_path_with_jitter_lower_nothing() {
	// The packets of a frame that leave one by one are no frames of their own: compared with each
	// other, jitter would look like a queue.
	for jitter in [0.002, 0.004, 0.008] {
		let samples = run(config(12_000), &another_site(jitter, Some(5.0)), motion, 60.0, no_steer);
		let low = min_kbps(&samples, 0.0, 60.0);
		assert_eq!(low, ceiling(12_000), "with {:.0} ms of jitter", jitter * 1000.0);
	}
}

#[test]
fn slower_packets_still_show_a_full_path() {
	let mut path = another_site(0.004, Some(5.0));
	path.capacity_changes = vec![(20.0, 5e6), (40.0, 100e6)];
	let samples = run(config(12_000), &path, motion, 70.0, no_steer);
	let high = max_kbps(&samples, 22.0, 40.0);
	assert!(high <= 5_000, "still at {high} kb/s");
	let low = min_kbps(&samples, 22.0, 40.0);
	assert!(low >= 2_000, "down to {low} kb/s on a 5 Mb/s path");
	assert!(min_kbps(&samples, 60.0, 70.0) >= ceiling(12_000) * 95 / 100);
}

#[test]
fn a_game_that_the_floor_is_too_low_for_gets_its_bitrate_back() {
	// For ten seconds the path takes less than the encoder can go down to, so the packets wait on
	// the host too.
	let mut path = another_site(0.004, Some(5.0));
	path.capacity_changes = vec![(20.0, 2e6), (30.0, 100e6)];
	let samples = run(config(12_000), &path, |_| Content::Heavy(3e6), 90.0, no_steer);
	assert!(between(&samples, 20.0, 31.0).any(|s| s.dropped));
	assert!(min_kbps(&samples, 75.0, 90.0) >= ceiling(12_000) * 95 / 100);
	assert!(between(&samples, 75.0, 90.0).all(|s| !s.dropped));
}
