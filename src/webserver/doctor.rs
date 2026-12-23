//! Stream Doctor 2.0's host side (`stream/doctor`): which stage of the host lost the owner's
//! stream time over the last [`WINDOW_SECONDS`], and the remedies the owner applies and undoes
//! for its stream only: a bitrate step-down, and Wi-Fi keep-awake.
//!
//! The doctor reads the frame timings the video pipeline already reports for every frame. A
//! picture is late when it took at least half a frame longer than the window's usual (median)
//! picture; the time a late picture lost in a stage is what it spent there beyond the stage's
//! median. The stages:
//!
//! - capture: the wait in the compositor's channel and the buffer's import;
//! - convert: colour conversion and the encoder's submit;
//! - encode: the wait for the encoder and its work;
//! - packetize, and send: the hand-over to the paced sender.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::session::manager::SessionManager;
use crate::session::stream::video::{FrameStats, StreamEvent, StreamInfo};

/// The span of the stage attribution.
pub const WINDOW_SECONDS: u32 = 30;
/// A step-down never goes below this.
pub const FLOOR_KBPS: u32 = 500;
/// The stages, in path order.
const STAGES: [&str; 5] = ["capture", "convert", "encode", "packetize", "send"];

/// One frame's time in each stage, in microseconds.
#[derive(Clone, Copy, Debug)]
struct Frame {
	at: Instant,
	stages: [u64; 5],
	total: u64,
}

impl Frame {
	fn of(stats: &FrameStats, at: Instant) -> Self {
		let us = |duration: Duration| duration.as_micros() as u64;
		Self {
			at,
			stages: [
				us(stats.channel_wait + stats.import),
				us(stats.convert + stats.submit),
				us(stats.consumer_queue + stats.encode_wait),
				us(stats.packetize),
				us(stats.send),
			],
			total: us(stats.total),
		}
	}
}

/// What the owner can have changed for its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remedy {
	/// A bitrate a fifth lower, in kb/s.
	BitrateStepdown,
	/// Datagrams in the video's gaps, in milliseconds between them (0: none).
	WifiKeepAwake,
}

impl Remedy {
	pub const ALL: [Self; 2] = [Self::BitrateStepdown, Self::WifiKeepAwake];

	pub fn id(self) -> &'static str {
		match self {
			Self::BitrateStepdown => "bitrate_stepdown",
			Self::WifiKeepAwake => "wifi_keep_awake",
		}
	}
}

/// A remedy in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trial {
	pub id: String,
	pub remedy: Remedy,
	pub applied: u32,
	pub previous: u32,
}

#[derive(Default)]
struct State {
	stream: Option<StreamInfo>,
	frames: VecDeque<Frame>,
	/// At most one of each remedy.
	trials: Vec<Trial>,
	/// How many there were, for their ids.
	started: u64,
}

/// The owner's stream's frame timings, and the remedies in force.
#[derive(Default)]
pub struct Doctor {
	state: Mutex<State>,
}

impl Doctor {
	/// A doctor that follows the streams of `manager`.
	pub fn spawn(manager: &SessionManager) -> Arc<Self> {
		let doctor = Arc::new(Self::default());
		let (current, mut events) = manager.join_stats();
		doctor.state.lock().unwrap().stream = current;
		let weak = Arc::downgrade(&doctor);
		tokio::spawn(async move {
			loop {
				let event = match events.recv().await {
					Ok(event) => event,
					Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
					Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
				};
				let Some(doctor) = weak.upgrade() else {
					break;
				};
				doctor.record(event, Instant::now());
			}
		});
		doctor
	}

	fn record(&self, event: StreamEvent, now: Instant) {
		let mut state = self.state.lock().unwrap();
		match event {
			StreamEvent::Started(info) => {
				*state = State {
					stream: Some(info),
					started: state.started,
					..State::default()
				};
			},
			StreamEvent::Frame(stats) => {
				state.frames.push_back(Frame::of(&stats, now));
				let window = Duration::from_secs(WINDOW_SECONDS.into());
				while state
					.frames
					.front()
					.is_some_and(|frame| now.duration_since(frame.at) > window)
				{
					state.frames.pop_front();
				}
			},
			StreamEvent::Stopped => {
				*state = State {
					started: state.started,
					..State::default()
				};
			},
		}
	}

	/// The owner's stream, and its stages over the window (`None` before its first pictures).
	pub fn window(&self, now: Instant) -> (Option<StreamInfo>, Option<serde_json::Value>) {
		let state = self.state.lock().unwrap();
		let Some(stream) = state.stream else {
			return (None, None);
		};
		let window = Duration::from_secs(WINDOW_SECONDS.into());
		let frames: Vec<Frame> = state
			.frames
			.iter()
			.filter(|frame| now.duration_since(frame.at) <= window)
			.copied()
			.collect();
		(Some(stream), host_stages(&frames, stream.fps, now))
	}

	/// The remedies in force.
	pub fn trials(&self) -> Vec<Trial> {
		self.state.lock().unwrap().trials.clone()
	}

	/// Start `remedy`, which changes `previous` to `applied`, unless it is in force.
	pub fn start_trial(&self, remedy: Remedy, previous: u32, applied: u32) -> Option<Trial> {
		let mut state = self.state.lock().unwrap();
		if state.trials.iter().any(|trial| trial.remedy == remedy) || state.stream.is_none() {
			return None;
		}
		state.started += 1;
		let trial = Trial {
			id: format!("t-{}", state.started),
			remedy,
			applied,
			previous,
		};
		state.trials.push(trial.clone());
		Some(trial)
	}

	/// What the stream took for trial `id`.
	pub fn set_applied(&self, id: &str, applied: u32) {
		let mut state = self.state.lock().unwrap();
		if let Some(trial) = state.trials.iter_mut().find(|trial| trial.id == id) {
			trial.applied = applied;
		}
	}

	/// End the trial `id`.
	pub fn end_trial(&self, id: &str) {
		self.state.lock().unwrap().trials.retain(|trial| trial.id != id);
	}
}

fn median(mut values: Vec<u64>) -> u64 {
	if values.is_empty() {
		return 0;
	}
	let middle = values.len() / 2;
	*values.select_nth_unstable(middle).1
}

/// `host_stages` of the window's `frames`, at `fps`.
fn host_stages(frames: &[Frame], fps: u32, now: Instant) -> Option<serde_json::Value> {
	if frames.is_empty() {
		return None;
	}
	let interval = 1_000_000 / u64::from(fps.max(1));
	let usual_total = median(frames.iter().map(|frame| frame.total).collect());
	let usual: Vec<u64> = (0..STAGES.len())
		.map(|stage| median(frames.iter().map(|frame| frame.stages[stage]).collect()))
		.collect();
	let late: Vec<&Frame> = frames
		.iter()
		.filter(|frame| frame.total >= usual_total + interval / 2)
		.collect();
	let mut lost = [0u64; 5];
	for frame in &late {
		for (stage, lost) in lost.iter_mut().enumerate() {
			*lost += frame.stages[stage].saturating_sub(usual[stage]);
		}
	}
	// A stage leads once the late pictures lost at least a frame's time in all.
	let dominant = (lost.iter().sum::<u64>() >= interval)
		.then(|| {
			lost.iter()
				.enumerate()
				.max_by_key(|(_, lost)| **lost)
				.map(|(stage, _)| STAGES[stage])
		})
		.flatten();
	let last_second = frames
		.iter()
		.filter(|frame| now.duration_since(frame.at) <= Duration::from_secs(1))
		.count() as u32;
	let lost_us: serde_json::Map<String, serde_json::Value> = STAGES
		.iter()
		.zip(lost)
		.map(|(stage, lost)| (stage.to_string(), lost.into()))
		.collect();
	Some(json!({
		"pictures": frames.len(),
		"late_pictures": late.len(),
		"dominant_stage": dominant,
		"lost_us": lost_us,
		// The pipeline counts what it sent; the other rates are the control stream's.
		"pipeline_rates": {
			"source_mhz": null,
			"capture_mhz": null,
			"submit_mhz": null,
			"output_mhz": last_second * 1000,
			"repeat_mhz": null,
		},
	}))
}

/// The bitrate a step-down from `current_kbps` asks for: a fifth lower, not below the floor;
/// `None` at the floor.
pub fn stepdown_target(current_kbps: u32) -> Option<u32> {
	let target = (current_kbps - current_kbps / 5).max(FLOOR_KBPS);
	(target < current_kbps).then_some(target)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn frame(at: Instant, stages: [u64; 5]) -> Frame {
		Frame {
			at,
			stages,
			total: stages.iter().sum(),
		}
	}

	#[test]
	fn late_pictures_blame_the_stage_that_lost_time() {
		let now = Instant::now();
		// 60 fps: a frame is 16.7 ms. 100 usual pictures of 5 ms, and 4 whose encode took 25 ms
		// longer.
		let mut frames: Vec<Frame> = (0..100).map(|_| frame(now, [1000, 1000, 2000, 500, 500])).collect();
		frames.extend((0..4).map(|_| frame(now, [1000, 1000, 27_000, 500, 500])));
		let stages = host_stages(&frames, 60, now).unwrap();
		assert_eq!(stages["pictures"], 104);
		assert_eq!(stages["late_pictures"], 4);
		assert_eq!(stages["dominant_stage"], "encode");
		assert_eq!(stages["lost_us"]["encode"], 100_000);
		assert_eq!(stages["lost_us"]["capture"], 0);
		assert_eq!(stages["pipeline_rates"]["output_mhz"], 104_000);
		// Steady pictures blame nothing.
		let steady: Vec<Frame> = (0..100).map(|_| frame(now, [1000, 1000, 2000, 500, 500])).collect();
		let stages = host_stages(&steady, 60, now).unwrap();
		assert_eq!(stages["late_pictures"], 0);
		assert!(stages["dominant_stage"].is_null());
		assert!(host_stages(&[], 60, now).is_none());
	}

	#[test]
	fn a_stepdown_is_a_fifth_above_the_floor() {
		assert_eq!(stepdown_target(20_000), Some(16_000));
		assert_eq!(stepdown_target(600), Some(500));
		assert_eq!(stepdown_target(500), None);
		assert_eq!(stepdown_target(300), None);
	}

	#[test]
	fn one_trial_of_a_remedy_while_a_stream_runs() {
		const STEPDOWN: Remedy = Remedy::BitrateStepdown;
		let doctor = Doctor::default();
		assert!(doctor.start_trial(STEPDOWN, 20_000, 16_000).is_none());
		doctor.state.lock().unwrap().stream = Some(StreamInfo {
			width: 1920,
			height: 1080,
			fps: 60,
			bitrate: 20_000_000,
			video_format: Default::default(),
			dynamic_range: Default::default(),
			chroma_sampling_type: Default::default(),
		});
		let trial = doctor.start_trial(STEPDOWN, 20_000, 16_000).unwrap();
		assert_eq!(trial.id, "t-1");
		assert!(doctor.start_trial(STEPDOWN, 16_000, 12_800).is_none());
		// Another remedy runs beside it.
		let other = doctor.start_trial(Remedy::WifiKeepAwake, 0, 5).unwrap();
		assert_eq!(other.id, "t-2");
		doctor.end_trial("t-9");
		assert_eq!(doctor.trials(), [trial, other.clone()]);
		doctor.end_trial("t-1");
		assert_eq!(doctor.trials(), [other]);
		// A new stream ends the trials.
		doctor.record(StreamEvent::Stopped, Instant::now());
		assert!(doctor.trials().is_empty());
	}
}
