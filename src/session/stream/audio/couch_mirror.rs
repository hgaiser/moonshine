//! Couch mirror: the session's sound also plays on the PC's speakers, for the people in the room
//! (Couch Party Audio's `couch_mirror` host output).
//!
//! The session's apps play to the session's own PipeWire, never to the PC's. While the mirror is
//! on, a copy of each mixed frame (from the [`AudioTee`]) goes to a playback stream on the user's
//! own PipeWire (the desktop's, at Moonshine's `$XDG_RUNTIME_DIR/pipewire-0`), which links it to
//! its default sink. The two clocks differ, so the mirror keeps at most [`MAX_QUEUE`] of sound
//! waiting, and plays silence when none waits.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::pipewire as pw;
use pw::properties::properties;

#[cfg(test)]
use super::AudioFrame;
use super::tee::AudioTee;
use super::{AudioChannels, SINK_SAMPLE_RATE, pipewire};

/// The most sound that waits for the PC's speakers.
const MAX_QUEUE: Duration = Duration::from_millis(150);
/// The playback stream's target buffer.
const TARGET: Duration = Duration::from_millis(40);
/// How long the mirror waits for the PC's PipeWire to answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the mirror moves the tee's frames to the stream's queue.
const PUMP_PERIOD: Duration = Duration::from_millis(10);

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
	/// The PipeWire socket; `None` is the desktop's.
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

	/// The same, playing to the PipeWire at `socket`.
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
				return Err(Unavailable(
					"The PC's PipeWire does not answer, or it has no speakers.".into(),
				));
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
	if let Err(reason) = play(tee, channels, server, stop, &ready) {
		tracing::warn!("The couch mirror cannot play: {}", reason.0);
		let _ = ready.send(Err(reason));
	}
}

/// The PC's sinks, and which is the default.
#[derive(Default)]
struct Sinks {
	/// A sink's node name and its description.
	descriptions: HashMap<String, String>,
	/// The default sink's node name.
	default: Option<String>,
	/// The description was sent to `ready`.
	announced: bool,
}

impl Sinks {
	/// The default sink's description, once the registry named it.
	fn endpoint(&self) -> Option<String> {
		let default = self.default.as_ref()?;
		Some(
			self.descriptions
				.get(default)
				.cloned()
				.unwrap_or_else(|| default.clone()),
		)
	}
}

/// The default sink's node name in the metadata's JSON (`{ "name": "alsa_output…" }`).
fn metadata_name(value: &str) -> Option<String> {
	let value: serde_json::Value = serde_json::from_str(value).ok()?;
	value.get("name")?.as_str().map(str::to_string)
}

fn play(
	tee: AudioTee,
	channels: AudioChannels,
	server: Option<std::path::PathBuf>,
	stop: Arc<AtomicBool>,
	ready: &std::sync::mpsc::Sender<Result<String, Unavailable>>,
) -> Result<(), Unavailable> {
	let unavailable = |what: &str, e: &dyn std::fmt::Display| Unavailable(format!("{what}: {e}"));
	pipewire::init();
	let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| unavailable("The mirror could not start", &e))?;
	let context =
		pw::context::ContextRc::new(&main_loop, None).map_err(|e| unavailable("The mirror could not start", &e))?;
	// The PC's own PipeWire: Moonshine's environment has the desktop's `$XDG_RUNTIME_DIR`.
	let props = server.map(|socket| properties! { *pw::keys::REMOTE_NAME => socket.display().to_string() });
	let core = context
		.connect_rc(props)
		.map_err(|e| unavailable("The PC's PipeWire cannot be reached", &e))?;

	let sinks: Rc<RefCell<Sinks>> = Rc::default();
	let announce = {
		let sinks = sinks.clone();
		let ready = ready.clone();
		move || {
			let mut sinks = sinks.borrow_mut();
			if sinks.announced {
				return;
			}
			if let Some(endpoint) = sinks.endpoint() {
				sinks.announced = true;
				let _ = ready.send(Ok(endpoint));
			}
		}
	};
	let announce = Rc::new(announce);
	let registry = core
		.get_registry_rc()
		.map_err(|e| unavailable("The PC's PipeWire does not answer", &e))?;
	let metadata: Rc<RefCell<Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>> = Rc::default();
	let _registry_listener = registry
		.add_listener_local()
		.global({
			let sinks = sinks.clone();
			let registry = registry.downgrade();
			let metadata = metadata.clone();
			let announce = announce.clone();
			move |global| {
				let Some(props) = global.props else { return };
				match global.type_ {
					pw::types::ObjectType::Node if props.get("media.class") == Some("Audio/Sink") => {
						let (Some(name), description) = (props.get("node.name"), props.get("node.description")) else {
							return;
						};
						sinks
							.borrow_mut()
							.descriptions
							.insert(name.to_string(), description.unwrap_or(name).to_string());
						announce();
					},
					pw::types::ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
						let Some(registry) = registry.upgrade() else { return };
						let Ok(proxy) = registry.bind::<pw::metadata::Metadata, _>(global) else {
							return;
						};
						let listener = proxy
							.add_listener_local()
							.property({
								let sinks = sinks.clone();
								let announce = announce.clone();
								move |subject, key, _type, value| {
									if subject == pw::core::PW_ID_CORE && key == Some("default.audio.sink") {
										sinks.borrow_mut().default = value.and_then(metadata_name);
										announce();
									}
									0
								}
							})
							.register();
						*metadata.borrow_mut() = Some((proxy, listener));
					},
					_ => {},
				}
			}
		})
		.register();

	// The stream plays the waiting sound, then silence.
	let count = channels as usize;
	let queue: Arc<Mutex<VecDeque<f32>>> = Arc::default();
	let stream = pw::stream::StreamRc::new(
		core.clone(),
		"Moonshine couch mirror",
		properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Playback",
			*pw::keys::MEDIA_ROLE => "Game",
			*pw::keys::APP_NAME => "Moonshine",
			*pw::keys::NODE_NAME => "moonshine-couch-mirror",
			*pw::keys::NODE_DESCRIPTION => "Moonshine couch mirror",
			*pw::keys::NODE_LATENCY => format!("{}/{SINK_SAMPLE_RATE}", TARGET.as_micros() as u32 * SINK_SAMPLE_RATE / 1_000_000),
		},
	)
	.map_err(|e| unavailable("The PC's PipeWire refused the stream", &e))?;
	let _stream_listener = stream
		.add_local_listener_with_user_data(())
		.process({
			let queue = queue.clone();
			move |stream, _| {
				let Some(mut buffer) = stream.dequeue_buffer() else {
					return;
				};
				let requested = buffer.requested() as usize;
				let Some(data) = buffer.datas_mut().first_mut() else {
					return;
				};
				let Some(bytes) = data.data() else { return };
				let capacity = bytes.len() / (4 * count);
				let frames = if requested == 0 {
					capacity
				} else {
					requested.min(capacity)
				};
				let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
				for out in bytes[..frames * count * 4].as_chunks_mut::<4>().0 {
					out.copy_from_slice(&queue.pop_front().unwrap_or(0.0).to_le_bytes());
				}
				drop(queue);
				let chunk = data.chunk_mut();
				*chunk.offset_mut() = 0;
				*chunk.stride_mut() = (count * 4) as i32;
				*chunk.size_mut() = (frames * count * 4) as u32;
			}
		})
		.register()
		.map_err(|e| unavailable("The PC's PipeWire refused the stream", &e))?;
	let format = pipewire::format_pod(pipewire::positions(channels));
	let mut params = [pw::spa::pod::Pod::from_bytes(&format).expect("the format is a pod")];
	stream
		.connect(
			pw::spa::utils::Direction::Output,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|e| unavailable("The PC's PipeWire refused the stream", &e))?;

	// Every 10 ms: the tee's frames into the queue, and the stop flag.
	let (frames, recycle) = tee.add();
	let max_queue = (MAX_QUEUE.as_micros() as usize * SINK_SAMPLE_RATE as usize / 1_000_000) * count;
	let pump = main_loop.loop_().add_timer({
		let main_loop = main_loop.downgrade();
		move |_| {
			if stop.load(Ordering::Relaxed) {
				if let Some(main_loop) = main_loop.upgrade() {
					main_loop.quit();
				}
				return;
			}
			let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
			while let Ok(frame) = frames.try_recv() {
				queue.extend(frame.buf.iter().copied());
				let _ = recycle.try_send(frame);
			}
			// Behind the PC's clock: the oldest sound goes, whole frames at a time.
			let excess = queue.len().saturating_sub(max_queue);
			queue.drain(..excess - excess % count);
		}
	});
	pump.update_timer(Some(PUMP_PERIOD), Some(PUMP_PERIOD));
	let _core_listener = core
		.add_listener_local()
		.error({
			let main_loop = main_loop.downgrade();
			move |id, _seq, _res, message| {
				if id == pw::core::PW_ID_CORE {
					tracing::warn!("The couch mirror stopped: the PC's PipeWire failed ({message}).");
					if let Some(main_loop) = main_loop.upgrade() {
						main_loop.quit();
					}
				}
			}
		})
		.register();
	main_loop.run();
	Ok(())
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

	#[test]
	fn the_default_sink_is_read_from_the_metadata() {
		assert_eq!(
			metadata_name(r#"{ "name": "alsa_output.pci" }"#).as_deref(),
			Some("alsa_output.pci")
		);
		assert_eq!(metadata_name("nonsense"), None);
	}

	/// The mirror plays to a real PipeWire (a session's own, here, as the "PC's"): a tone that goes
	/// into the tee comes out of that PipeWire's sink. Skipped without pipewire and WirePlumber 0.5.
	#[test]
	fn the_mirror_plays_the_sound_on_a_pipewire() {
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;

		if let Err(e) = pipewire::daemon::check_wireplumber() {
			eprintln!("skipped: {e}");
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let pc = pipewire::PipeWireAudio::start(dir.path(), AudioChannels::Stereo, false, stop.clone()).unwrap();
		let socket = pc.socket();
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(64);
		let (_frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);
		pc.run(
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
		assert_eq!(mirror.endpoint().as_deref(), Some("Moonshine"));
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
			tee.copy(&AudioFrame { buf, capture_ts_ms: 0 });
			std::thread::sleep(Duration::from_millis(10));
			while let Ok(frame) = frame_rx.try_recv() {
				loudest = frame.buf.iter().fold(loudest, |peak, sample| peak.max(sample.abs()));
			}
		}
		assert!(loudest > 0.3, "the sink peaked at {loudest}");
		assert_eq!(mirror.set(false), Ok(true));
		assert!(mirror.endpoint().is_none());
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).ok();
	}
}
