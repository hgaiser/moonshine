//! The one controller of a stream's rate: from the client's feedback, the encoder's bitrate, the
//! share of video FEC and whether audio packets go out twice.
//!
//! The controller does no I/O and has no clock: the control task gives it each report with the
//! time, and sends the [`RatePlan`] it returns to the encode loop and the audio sender.
//!
//! Its estimate is the video wire rate the path takes: the video datagrams, data and parity, in
//! bit/s. The arrival reports measure only these, so the estimate and the measurement have one
//! unit. Audio has its own socket and is not in it.

mod estimator;
#[cfg(test)]
mod sim;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use self::estimator::{Estimator, Observation, Usage};
use super::client_fec::{AutoFec, FecReport};
use super::congestion::{ArrivalReport, SendLog};
use super::link_notice::LinkNotice;
use super::rate::{self, MaxBitrate, Outcome};
use super::video_bitrate_within;

/// The least video wire rate the controller lowers to, in bit/s.
const FLOOR_BPS: f64 = 1_000_000.0;

/// The share of a video datagram that is payload; the rest is the RTP and video headers.
const PAYLOAD_SHARE: f64 = 0.97;

/// A decrease takes the estimate to this share of what arrived.
const DECREASE: f64 = 0.85;

/// A stream that sends at least this share of the estimate fills it: a decrease takes
/// [`DECREASE`] of what arrived, which is what the path carries.
const APP_LIMITED: f64 = 0.8;

/// A stream that sends less than this share of the estimate is quiet: a decrease keeps most of
/// the estimate, so one moment of congestion on a quiet screen does not hold back a game after
/// it. Between the two, a decrease takes [`DECREASE`] of what the stream sends.
const QUIET: f64 = 0.3;

/// The least time between two decreases, so one congestion event is not counted twice.
const DECREASE_INTERVAL: Duration = Duration::from_millis(300);

/// Far from the rate of the last decrease, the estimate grows this much each second.
const INCREASE_FAR: f64 = 1.08;

/// Near that rate, it grows this many bit/s each second.
const INCREASE_NEAR_BPS: f64 = 500_000.0;

/// Increases stop at this multiple of the rate sent recently.
const SENT_HEADROOM: f64 = 1.5;

/// Loss outside outages above this share, over [`LOSS_WINDOW`], lowers the estimate (as in GCC).
const HIGH_LOSS: f64 = 0.10;

/// Loss outside outages above this share, over [`LOSS_WINDOW`], stops increases.
const LOW_LOSS: f64 = 0.02;

/// The time over which loss is counted. A full queue drops the tails of the frames, so one report
/// may be clean and the next lossy.
const LOSS_WINDOW: Duration = Duration::from_secs(1);

/// After a queue or an outage, FEC does not go up for this long: the loss of that time is not
/// random.
const CONGESTION_HOLD: Duration = Duration::from_millis(1500);

/// A report with at least this share lost turns on the audio repeats, for [`REPEAT_HOLD`].
const REPEAT_LOSS: f64 = 0.01;
const REPEAT_HOLD: Duration = Duration::from_secs(5);

/// The repeats may take at most this share of the estimate (1 / 10).
const REPEAT_SHARE: f64 = 10.0;

/// A plan goes to the encoder when its bitrate changes by at least this share (or goes down).
const PLAN_STEP: f64 = 0.02;

/// How the client's bitrate maps to the encoder's.
///
/// A client bitrate gives a video wire rate, with the FEC share of the launch. A FEC share that
/// changes later changes the split of that wire rate between data and parity, not the wire rate:
/// data = wire / (1 + share).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
	/// The bitrate the client launched with, in kb/s.
	pub launch_kbps: u32,
	/// The most a request may set.
	pub max: MaxBitrate,
	/// The host's share of video FEC, in percent, which a launch leaves room for.
	pub host_fec_percent: u8,
	/// The audio inside the client's bitrate (a Moonlight launch), in bit/s. `None` when the
	/// client's bitrate is the encoder's own.
	pub audio_bps: Option<usize>,
	/// The share of video FEC at launch, in percent of the data.
	pub launch_fec_percent: u8,
}

impl Budget {
	/// The video wire rate for a client bitrate of `kbps`, in bit/s.
	pub fn wire_bps(&self, kbps: u32) -> f64 {
		let bitrate = kbps as usize * 1000;
		let encoder = match self.audio_bps {
			Some(audio) => {
				video_bitrate_within(bitrate, self.launch_fec_percent, audio).min(self.most_encoder_bps(kbps))
			},
			None => bitrate,
		};
		encoder as f64 * (1.0 + f64::from(self.launch_fec_percent) / 100.0) / PAYLOAD_SHARE
	}

	/// The encoder's bitrate for a client bitrate of `kbps`, with `fec_percent` FEC.
	pub fn encoder_bps(&self, kbps: u32, fec_percent: u8) -> f64 {
		(self.wire_bps(kbps) * PAYLOAD_SHARE / (1.0 + f64::from(fec_percent) / 100.0))
			.min(self.most_encoder_bps(kbps) as f64)
	}

	/// The most the encoder gets for a client bitrate of `kbps`, whatever the FEC, in bit/s: what
	/// a launch at that bitrate gives it, or at a lower one, what this launch gave it.
	fn most_encoder_bps(&self, kbps: u32) -> usize {
		let bitrate = kbps.max(self.launch_kbps) as usize * 1000;
		match self.audio_bps {
			Some(audio) => video_bitrate_within(bitrate, self.host_fec_percent, audio),
			None => bitrate,
		}
	}

	/// The most the encoder gets in this stream, in bit/s, which it has to be made for.
	pub fn peak_encoder_bps(&self) -> usize {
		self.most_encoder_bps(self.max.kbps)
	}
}

/// How the share of video FEC is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FecPolicy {
	/// A fixed share, in percent of the data.
	Fixed(u8),
	/// From the client's FEC reports, starting at this share.
	Auto(u8),
}

/// What the controller starts from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RateConfig {
	pub budget: Budget,
	pub fec: FecPolicy,
	/// Whether the host lowers the bitrate for the path (`adaptive_bitrate`).
	pub adaptive: bool,
	/// The wire rate of one more copy of each audio packet, when the client takes repeats.
	pub audio_repeat_bps: Option<u64>,
}

/// Where the bitrate stands against the one the client asked for (as in link notices, 0x5538).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkState {
	/// At the client's bitrate.
	Full,
	/// Below it, for the path.
	Limited,
	/// At the floor.
	Floor,
}

/// What the controller decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RatePlan {
	/// The encoder's bitrate, in bit/s.
	pub encoder_bps: u32,
	/// The share of video FEC, in percent of the data.
	pub fec_percent: u8,
	/// Whether audio packets go out twice.
	pub audio_repeats: bool,
	pub link: LinkState,
}

/// The answer to a client's bitrate request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClientBitrate {
	pub plan: RatePlan,
	/// The bitrate set, in the client's unit.
	pub kbps: u32,
	pub outcome: Outcome,
}

pub(crate) struct RateController {
	budget: Budget,
	adaptive: bool,
	audio_repeat_bps: Option<u64>,
	/// The client's bitrate, in its unit.
	target_kbps: u32,
	/// The client set a bitrate: the host no longer lowers it.
	client_steers: bool,
	fec_percent: u8,
	auto_fec: Option<AutoFec>,
	estimator: Estimator,
	/// The video wire rate the path takes, in bit/s; `None` before the first report.
	estimate_bps: Option<f64>,
	/// The most video that arrived while the path was clean: increases may go back to it, even
	/// when the stream sends little.
	proven_bps: f64,
	/// The rate at which the path last showed a queue.
	congestion_point_bps: Option<f64>,
	last_decrease: Option<Instant>,
	last_update: Option<Instant>,
	/// The packets lost outside outages, and all packets, of each report in the last
	/// [`LOSS_WINDOW`].
	losses: VecDeque<(Instant, usize, usize)>,
	last_congestion: Option<Instant>,
	last_loss: Option<Instant>,
	/// The plan the encoder has.
	plan: RatePlan,
}

impl RateController {
	pub fn new(config: RateConfig, now: Instant) -> Self {
		let (fec_percent, auto_fec) = match config.fec {
			FecPolicy::Fixed(percent) => (percent, None),
			FecPolicy::Auto(percent) => (percent, Some(AutoFec::new(percent, now))),
		};
		let mut controller = Self {
			budget: config.budget,
			adaptive: config.adaptive,
			audio_repeat_bps: config.audio_repeat_bps,
			target_kbps: config.budget.launch_kbps,
			client_steers: false,
			fec_percent,
			auto_fec,
			estimator: Estimator::new(),
			estimate_bps: None,
			proven_bps: 0.0,
			congestion_point_bps: None,
			last_decrease: None,
			last_update: None,
			losses: VecDeque::new(),
			last_congestion: None,
			last_loss: None,
			plan: RatePlan {
				encoder_bps: 0,
				fec_percent,
				audio_repeats: false,
				link: LinkState::Full,
			},
		};
		controller.plan = controller.make_plan(now);
		controller
	}

	/// The plan the encoder has now.
	pub fn plan(&self) -> RatePlan {
		self.plan
	}

	/// The encoder's bitrate at the client's bitrate.
	fn target_encoder_bps(&self) -> f64 {
		self.budget.encoder_bps(self.target_kbps, self.fec_percent)
	}

	/// The wire rate of the encoder's bitrate `encoder_bps` with the current FEC.
	fn wire_bps(&self, encoder_bps: f64) -> f64 {
		encoder_bps * (1.0 + f64::from(self.fec_percent) / 100.0) / PAYLOAD_SHARE
	}

	/// The encoder's bitrate that fills the wire rate `wire_bps` with the current FEC.
	fn encoder_for_wire(&self, wire_bps: f64) -> f64 {
		wire_bps * PAYLOAD_SHARE / (1.0 + f64::from(self.fec_percent) / 100.0)
	}

	fn ceiling_bps(&self) -> f64 {
		self.wire_bps(self.target_encoder_bps())
	}

	fn floor_bps(&self) -> f64 {
		FLOOR_BPS.min(self.ceiling_bps())
	}

	/// Where the bitrate stands, for a link notice (0x5538).
	pub fn link_notice(&self) -> LinkNotice {
		LinkNotice {
			state: self.plan.link,
			ceiling_kbps: (self.target_encoder_bps() / 1000.0) as u32,
			current_kbps: self.plan.encoder_bps / 1000,
		}
	}

	/// Whether the host lowers the bitrate now.
	fn limits(&self) -> bool {
		self.adaptive && !self.client_steers
	}

	fn make_plan(&self, now: Instant) -> RatePlan {
		let target = self.target_encoder_bps();
		let (encoder, link) = match self.estimate_bps.filter(|_| self.limits()) {
			Some(estimate) if estimate < self.ceiling_bps() * 0.999 => {
				let link = if estimate <= self.floor_bps() * 1.001 {
					LinkState::Floor
				} else {
					LinkState::Limited
				};
				(self.encoder_for_wire(estimate).min(target), link)
			},
			_ => (target, LinkState::Full),
		};
		let estimate = self
			.estimate_bps
			.filter(|_| self.limits())
			.unwrap_or_else(|| self.ceiling_bps());
		let audio_repeats = self.audio_repeat_bps.is_some_and(|bps| {
			bps as f64 * REPEAT_SHARE <= estimate && self.last_loss.is_some_and(|at| since(now, at) < REPEAT_HOLD)
		});
		RatePlan {
			encoder_bps: encoder as u32,
			fec_percent: self.fec_percent,
			audio_repeats,
			link,
		}
	}

	/// The plan after a change, when the encoder or the audio must get it.
	fn replan(&mut self, now: Instant) -> Option<RatePlan> {
		let next = self.make_plan(now);
		let previous = self.plan;
		let encoder_step = f64::from(next.encoder_bps) / f64::from(previous.encoder_bps.max(1)) - 1.0;
		let send = next.fec_percent != previous.fec_percent
			|| next.audio_repeats != previous.audio_repeats
			|| next.link != previous.link
			|| encoder_step < 0.0
			|| encoder_step >= PLAN_STEP;
		if !send {
			return None;
		}
		if next.link != previous.link || encoder_step <= -0.05 {
			tracing::info!(
				"The rate controller sets the encoder to {} kb/s ({:?}, FEC {}%).",
				next.encoder_bps / 1000,
				next.link,
				next.fec_percent
			);
		} else {
			tracing::debug!(
				"The rate controller sets the encoder to {} kb/s ({:?}, FEC {}%, audio repeats {}).",
				next.encoder_bps / 1000,
				next.link,
				next.fec_percent,
				next.audio_repeats
			);
		}
		self.plan = next;
		Some(next)
	}

	/// An arrival report (0x5547). The new plan, when it changes.
	pub fn arrivals(&mut self, report: &ArrivalReport, log: &SendLog, now: Instant) -> Option<RatePlan> {
		let observation = self.estimator.observe(report, log);
		tracing::trace!("Path: {observation:?}");
		if observation.loss >= REPEAT_LOSS {
			self.last_loss = Some(now);
		}
		if observation.usage == Usage::Overuse || observation.outage {
			self.last_congestion = Some(now);
		}
		self.losses
			.push_back((now, observation.spread_lost, observation.counted));
		while self
			.losses
			.front()
			.is_some_and(|(at, _, _)| since(now, *at) > LOSS_WINDOW)
		{
			self.losses.pop_front();
		}
		if self.limits() {
			self.update_estimate(&observation, now);
		}
		self.last_update = Some(now);
		self.replan(now)
	}

	fn update_estimate(&mut self, observation: &Observation, now: Instant) {
		let ceiling = self.ceiling_bps();
		let floor = self.floor_bps();
		let estimate = self.estimate_bps.unwrap_or(ceiling).min(ceiling);
		let may_decrease = self.last_decrease.is_none_or(|at| since(now, at) >= DECREASE_INTERVAL);
		let mut next = estimate;
		let clean = observation.usage != Usage::Overuse && observation.loss < LOW_LOSS && !observation.outage;
		if clean && let Some(received) = observation.received_bps {
			self.proven_bps = self.proven_bps.max(received);
		}
		let window_loss = self.window_loss(now);

		if observation.usage == Usage::Overuse && may_decrease {
			// A queue that grows shows that the path is full at the rate sent: what arrives is
			// what it carries. A stream that sends much less than the estimate keeps most of it.
			let (target, measured) = decrease_target(observation, estimate, DECREASE * estimate);
			next = target.min(estimate);
			self.decreased(next, measured, now);
			tracing::debug!(
				"A queue grows on the path: the estimate goes from {} to {} kb/s.",
				estimate as u32 / 1000,
				next as u32 / 1000
			);
		} else if window_loss.is_some_and(|loss| loss > HIGH_LOSS) && may_decrease {
			let loss = window_loss.unwrap_or_default();
			let (target, measured) = decrease_target(observation, estimate, estimate * (1.0 - loss / 2.0));
			next = target.min(estimate);
			self.decreased(next, measured, now);
			// The loss counted so far led to this decrease.
			self.losses.clear();
			tracing::debug!(
				"The path loses {:.0}% of the video: the estimate goes from {} to {} kb/s.",
				loss * 100.0,
				estimate as u32 / 1000,
				next as u32 / 1000
			);
		} else if observation.usage != Usage::Overuse
			&& window_loss.unwrap_or(observation.spread_loss) < LOW_LOSS
			&& !observation.outage
			&& may_decrease
		{
			let elapsed = self
				.last_update
				.map_or(0.0, |at| since(now, at).min(Duration::from_secs(1)).as_secs_f64());
			let near = self.congestion_point_bps.is_some_and(|point| estimate >= 0.9 * point);
			let grown = if near {
				estimate + INCREASE_NEAR_BPS * elapsed
			} else {
				estimate * INCREASE_FAR.powf(elapsed)
			};
			// Not far above what the stream sends, unless back to a rate the path carried.
			let cap = observation
				.sent_long_bps
				.map_or(f64::MAX, |sent| SENT_HEADROOM * sent)
				.max(self.proven_bps);
			next = grown.min(cap.max(estimate));
			if self.congestion_point_bps.is_some_and(|point| next > 1.15 * point) {
				self.congestion_point_bps = None;
			}
		}
		self.estimate_bps = Some(next.clamp(floor, ceiling));
	}

	/// The loss outside outages over the last [`LOSS_WINDOW`], once the reports span half of it.
	fn window_loss(&self, now: Instant) -> Option<f64> {
		let oldest = self.losses.front()?.0;
		if since(now, oldest) < LOSS_WINDOW / 2 {
			return None;
		}
		let (lost, counted) = self
			.losses
			.iter()
			.fold((0, 0), |(lost, counted), (_, l, c)| (lost + l, counted + c));
		Some(lost as f64 / counted.max(1) as f64)
	}

	/// The estimate went down to `to`. `measured`: from what arrived, so the path showed its
	/// rate; a decrease of an app-limited stream shows nothing about it.
	fn decreased(&mut self, to: f64, measured: bool, now: Instant) {
		if measured {
			self.congestion_point_bps = Some(to / DECREASE);
		}
		self.last_decrease = Some(now);
	}

	/// A FEC report (0x5539). The new plan, when it changes.
	pub fn fec_report(&mut self, report: &FecReport, now: Instant) -> Option<RatePlan> {
		if report.loss().is_some_and(|loss| loss >= REPEAT_LOSS) {
			self.last_loss = Some(now);
		}
		// Loss after a queue or an outage is not random: more parity does not repair it.
		let congested = self.last_congestion.is_some_and(|at| since(now, at) < CONGESTION_HOLD);
		if !congested
			&& let Some(fec) = &mut self.auto_fec
			&& let Some(percent) = fec.update(report, now)
		{
			tracing::info!(
				"The client's FEC reports set video FEC to {percent}% ({} of {} shards missing, {} blocks lost).",
				report.missing_shards,
				report.data_shards + report.parity_shards,
				report.unrecovered_blocks
			);
			// Without this, clamping the estimate to a lower FEC's ceiling makes more parity
			// look like a slower path and cuts the bitrate until the estimate grows back; if the
			// higher wire rate overflows the path, arrival reports will lower it.
			let full = self
				.estimate_bps
				.is_some_and(|estimate| estimate >= self.ceiling_bps() * 0.999);
			self.fec_percent = percent;
			if full {
				self.estimate_bps = Some(self.ceiling_bps());
			}
		}
		self.replan(now)
	}

	/// A client's bitrate request (0x553C with a bitrate): it sets the bitrate, and the host no
	/// longer lowers it, as the protocol says.
	pub fn client_bitrate(&mut self, requested_kbps: u32, now: Instant) -> ClientBitrate {
		let (kbps, outcome) = rate::plan_bitrate(requested_kbps, self.budget.max);
		self.target_kbps = kbps;
		if !self.client_steers && self.adaptive {
			tracing::info!("The client set the bitrate: the host no longer lowers it for the path.");
		}
		self.client_steers = true;
		let _ = self.replan(now);
		self.plan = self.make_plan(now);
		ClientBitrate {
			plan: self.plan,
			kbps,
			outcome,
		}
	}

	/// The bitrate of the launch, in the client's unit.
	pub fn launch_kbps(&self) -> u32 {
		self.budget.launch_kbps
	}

	/// The bitrate the stream runs at, in the client's unit (the answer to a query).
	pub fn stream_kbps(&self) -> u32 {
		let target = self.target_encoder_bps();
		if f64::from(self.plan.encoder_bps) < target * 0.999 && target > 0.0 {
			(f64::from(self.target_kbps) * f64::from(self.plan.encoder_bps) / target).round() as u32
		} else {
			self.target_kbps
		}
	}
}

/// Where a decrease takes the estimate, and whether that comes from what arrived. A stream that
/// fills the estimate goes to [`DECREASE`] of what arrived; one that sends a large part of it to
/// [`DECREASE`] of what it sends; a quiet one to `quiet`. A decrease always lowers the estimate:
/// while a backlog drains, the stream can send more than the estimate, and [`DECREASE`] of that
/// is no decrease, so it takes [`DECREASE`] of the estimate then.
fn decrease_target(observation: &Observation, estimate: f64, quiet: f64) -> (f64, bool) {
	let (target, measured) = match (observation.received_bps, observation.sent_bps) {
		(Some(received), Some(sent)) if sent >= APP_LIMITED * estimate => (DECREASE * received, true),
		(_, Some(sent)) if sent >= QUIET * estimate => (DECREASE * sent, false),
		_ => (quiet, false),
	};
	if target < estimate {
		(target, measured)
	} else {
		(DECREASE * estimate, false)
	}
}

fn since(now: Instant, at: Instant) -> Duration {
	now.saturating_duration_since(at)
}
