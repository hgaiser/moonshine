//! Couch mirror: the session's sound also plays on the PC's speakers, for the people in the room
//! (Couch Party Audio's `couch_mirror` host output).
//!
//! The session's apps play to Moonshine's own sound server, never to the PC's. While the mirror
//! is on, a copy of each mixed frame (from the [`AudioTee`]) goes to a playback stream on the
//! user's own sound server (PulseAudio or PipeWire's PulseAudio server, found as any PulseAudio
//! client finds it: `PULSE_SERVER`, else `$XDG_RUNTIME_DIR/pulse/native`), on its default sink.
//! The two clocks differ, so the mirror keeps at most [`MAX_QUEUE`] of sound waiting, and plays
//! silence when none waits.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pulseaudio::protocol as pulse;
use pulseaudio::{AsPlaybackSource as _, Client};

use super::tee::AudioTee;
use super::{AudioChannels, SINK_SAMPLE_RATE};

/// The most sound that waits for the PC's speakers.
const MAX_QUEUE: Duration = Duration::from_millis(150);
/// The playback stream's target buffer.
const TARGET: Duration = Duration::from_millis(40);
/// How long the mirror waits for the PC's sound server to answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Why the mirror cannot play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unavailable(pub String);

struct Running {
	stop: Arc<AtomicBool>,
	/// The sink's description.
	endpoint: String,
}

/// The session's couch mirror.
pub(crate) struct CouchMirror {
	/// The session's sound; `None` where there is none to mirror (a test, a party without audio).
	tee: Option<AudioTee>,
	channels: AudioChannels,
	/// The sound server's socket; `None` finds it as PulseAudio clients do.
	server: Option<std::path::PathBuf>,
	running: Mutex<Option<Running>>,
}

impl Default for CouchMirror {
	fn default() -> Self {
		Self {
			tee: None,
			channels: AudioChannels::Stereo,
			server: None,
			running: Mutex::default(),
		}
	}
}

impl CouchMirror {
	/// A mirror of the sound `tee` copies, in `channels`.
	pub fn new(tee: AudioTee, channels: AudioChannels) -> Self {
		Self {
			tee: Some(tee),
			channels,
			server: None,
			running: Mutex::default(),
		}
	}

	/// The same, playing to the sound server at `socket`.
	#[cfg(test)]
	fn with_server(tee: AudioTee, channels: AudioChannels, socket: std::path::PathBuf) -> Self {
		let mut mirror = Self::new(tee, channels);
		mirror.server = Some(socket);
		mirror
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Option<Running>> {
		self.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}

	/// Whether the sound plays on the PC's speakers, and on which.
	pub fn endpoint(&self) -> Option<String> {
		self.lock().as_ref().map(|running| running.endpoint.clone())
	}

	/// Turn the mirror on or off: whether that changed it.
	pub fn set(&self, on: bool) -> Result<bool, Unavailable> {
		let mut running = self.lock();
		if !on {
			let Some(running) = running.take() else {
				return Ok(false);
			};
			running.stop.store(true, Ordering::Relaxed);
			tracing::info!("The session's sound no longer plays on the PC's speakers.");
			return Ok(true);
		}
		if running.is_some() {
			return Ok(false);
		}
		let Some(tee) = self.tee.clone() else {
			return Err(Unavailable("This session has no sound to play.".into()));
		};
		let stop = Arc::new(AtomicBool::new(false));
		let (ready, started) = std::sync::mpsc::channel();
		let (channels, server) = (self.channels, self.server.clone());
		let thread_stop = stop.clone();
		std::thread::Builder::new()
			.name("couch-mirror".into())
			.spawn(move || mirror(tee, channels, server, thread_stop, ready))
			.map_err(|e| Unavailable(format!("The mirror could not start: {e}")))?;
		let endpoint = match started.recv_timeout(CONNECT_TIMEOUT) {
			Ok(Ok(endpoint)) => endpoint,
			Ok(Err(reason)) => return Err(reason),
			Err(_) => {
				stop.store(true, Ordering::Relaxed);
				return Err(Unavailable("The PC's sound server does not answer.".into()));
			},
		};
		tracing::info!("The session's sound also plays on the PC's speakers ({endpoint}).");
		*running = Some(Running { stop, endpoint });
		Ok(true)
	}

	/// The native API's `host_output`.
	pub fn json(&self) -> serde_json::Value {
		match self.endpoint() {
			Some(endpoint) => serde_json::json!({
				"mode": "couch_mirror",
				"configurable": true,
				"endpoint_name": endpoint,
				"reason": null,
				"message": null,
			}),
			None if self.tee.is_none() => serde_json::json!({
				"mode": "remote_only",
				"configurable": false,
				"endpoint_name": null,
				"reason": "endpoint_unavailable",
				"message": "This session has no sound to play.",
			}),
			None => serde_json::json!({
				"mode": "remote_only",
				"configurable": true,
				"endpoint_name": null,
				"reason": null,
				"message": null,
			}),
		}
	}
}

impl Drop for CouchMirror {
	fn drop(&mut self) {
		if let Some(running) = self.lock().take() {
			running.stop.store(true, Ordering::Relaxed);
		}
	}
}

/// The mirror's thread: play the tee's frames until `stop`. `ready` gets the sink's description
/// once the stream plays, or why it cannot.
fn mirror(
	tee: AudioTee,
	channels: AudioChannels,
	server: Option<std::path::PathBuf>,
	stop: Arc<AtomicBool>,
	ready: std::sync::mpsc::Sender<Result<String, Unavailable>>,
) {
	let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
		Ok(runtime) => runtime,
		Err(e) => {
			let _ = ready.send(Err(Unavailable(format!("The mirror could not start: {e}"))));
			return;
		},
	};
	let count = channels as usize;
	let queue: Arc<Mutex<VecDeque<f32>>> = Arc::default();
	let started = runtime.block_on(async {
		let unavailable = |what: &str, e: &dyn std::fmt::Display| Unavailable(format!("{what}: {e}"));
		let client = match server {
			Some(socket) => std::os::unix::net::UnixStream::connect(socket)
				.map_err(pulseaudio::ClientError::from)
				.and_then(|socket| Client::new_unix(c"Moonshine", socket, None::<Vec<u8>>)),
			None => Client::from_env(c"Moonshine"),
		}
		.map_err(|e| unavailable("The PC's sound server cannot be reached", &e))?;
		let info = client
			.server_info()
			.await
			.map_err(|e| unavailable("The PC's sound server does not answer", &e))?;
		let sink = info
			.default_sink_name
			.ok_or_else(|| Unavailable("The PC has no speakers.".into()))?;
		let endpoint = match client.sink_info_by_name(sink.clone()).await {
			Ok(sink_info) => sink_info.description.unwrap_or(sink.clone()),
			Err(_) => sink.clone(),
		}
		.to_string_lossy()
		.into_owned();
		let frame_bytes = (count * 4) as u32;
		let bytes = |duration: Duration| (duration.as_micros() as u32 * SINK_SAMPLE_RATE / 1_000_000) * frame_bytes;
		let params = pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::Float32Le,
				channels: count as u8,
				sample_rate: SINK_SAMPLE_RATE,
			},
			channel_map: channels.map(),
			cvolume: Some(pulse::ChannelVolume::norm(count as u8)),
			sink_name: Some(sink),
			buffer_attr: pulse::stream::BufferAttr {
				max_length: u32::MAX,
				target_length: bytes(TARGET),
				pre_buffering: bytes(TARGET),
				minimum_request_length: u32::MAX,
				fragment_size: u32::MAX,
			},
			flags: pulse::stream::StreamFlags {
				adjust_latency: true,
				..Default::default()
			},
			..Default::default()
		};
		let source_queue = queue.clone();
		// The callback fills the server's requests: the waiting sound, then silence.
		let source = move |buf: &mut [u8]| {
			let mut queue = source_queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
			let (samples, _) = buf.as_chunks_mut::<4>();
			for sample in samples.iter_mut() {
				*sample = queue.pop_front().unwrap_or(0.0).to_le_bytes();
			}
			samples.len() * 4
		};
		let stream = client
			.create_playback_stream(params, source.as_playback_source())
			.await
			.map_err(|e| unavailable("The PC's sound server refused the stream", &e))?;
		Ok::<_, Unavailable>((client, stream, endpoint))
	});
	let (client, stream, endpoint) = match started {
		Ok(started) => started,
		Err(reason) => {
			tracing::warn!("The couch mirror cannot play: {}", reason.0);
			let _ = ready.send(Err(reason));
			return;
		},
	};
	let _ = ready.send(Ok(endpoint));
	let (frames, recycle) = tee.add();
	let max_queue = (MAX_QUEUE.as_micros() as usize * SINK_SAMPLE_RATE as usize / 1_000_000) * count;
	while !stop.load(Ordering::Relaxed) {
		let Ok(frame) = frames.recv_timeout(Duration::from_millis(100)) else {
			continue;
		};
		{
			let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
			queue.extend(frame.buf.iter().copied());
			// Behind the PC's clock: the oldest sound goes, whole frames at a time.
			let excess = queue.len().saturating_sub(max_queue);
			queue.drain(..excess - excess % count);
		}
		let _ = recycle.try_send(frame);
	}
	runtime.block_on(async {
		let _ = stream.delete().await;
	});
	drop(client);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_mirror_without_sound_says_why() {
		let mirror = CouchMirror::default();
		assert!(mirror.set(true).is_err());
		assert_eq!(mirror.json()["reason"], "endpoint_unavailable");
		assert_eq!(mirror.set(false), Ok(false));
	}

	/// The mirror plays to a real PulseAudio server (Moonshine's own, here): a tone that goes into
	/// the tee comes out of the server's mix.
	#[test]
	fn the_mirror_plays_the_sound_on_a_sound_server() {
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;

		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(64);
		let (_frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		super::super::pulse_server::PulseServer::spawn(
			listener,
			AudioChannels::Stereo,
			10,
			frame_tx,
			frame_recycle_rx,
			AudioTee::default(),
			None,
			stop.clone(),
		)
		.unwrap();

		let tee = AudioTee::default();
		let mirror = CouchMirror::with_server(tee.clone(), AudioChannels::Stereo, socket);
		assert_eq!(mirror.set(true), Ok(true));
		assert_eq!(mirror.endpoint().as_deref(), Some("Moonshine virtual output"));
		assert_eq!(mirror.json()["mode"], "couch_mirror");
		assert_eq!(mirror.set(true), Ok(false));

		// The session's sound: a 440 Hz tone in 10 ms frames, for a second.
		let mut loudest = 0f32;
		for n in 0..100usize {
			let buf: Vec<f32> = (0..480 * 2)
				.map(|i| {
					let t = (n * 480 + i / 2) as f32 / SINK_SAMPLE_RATE as f32;
					0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
				})
				.collect();
			tee.copy(&super::super::pulse_server::AudioFrame { buf, capture_ts_ms: 0 });
			std::thread::sleep(Duration::from_millis(10));
			while let Ok(frame) = frame_rx.try_recv() {
				loudest = frame.buf.iter().fold(loudest, |peak, sample| peak.max(sample.abs()));
			}
		}
		assert!(loudest > 0.3, "the server's mix peaked at {loudest}");
		assert_eq!(mirror.set(false), Ok(true));
		assert!(mirror.endpoint().is_none());
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).ok();
	}
}
