//! Moonshine's side of the session's PipeWire: the sink and the microphone, as Moonshine's own
//! streams.
//!
//! - The sink is a capture stream with `media.class = Audio/Sink`. WirePlumber makes it the
//!   default sink, and links the applications' playback streams to it. Its samples go to the
//!   [`SampleRing`] that Moonshine's clock reads.
//! - The microphone is a playback stream with `media.class = Audio/Source`. WirePlumber makes it
//!   the default source. It plays the client's microphone, from the ring that the clock fills.
//! - The registry tells which application records from the microphone, so that the client opens
//!   its microphone only then.
//!
//! One thread runs the daemons and this client. Moonshine connects by the socket's path: its own
//! `$XDG_RUNTIME_DIR` is the desktop's, so a default connection would create the sink on the
//! desktop's PipeWire.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;

use super::daemon::{Daemons, Layout};
use super::ring::SampleRing;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::audio::{AudioChannels, SINK_SAMPLE_RATE};

/// The sink's node name. The default sink in the session's metadata names it.
pub(super) const SINK_NAME: &str = "moonshine";

/// The microphone's node name.
pub(super) const SOURCE_NAME: &str = "moonshine-microphone";

/// The quantum that Moonshine's streams ask for: 5 ms.
const QUANTUM: u32 = 240;

/// How often the thread checks that the daemons still run.
const DAEMON_CHECK: Duration = Duration::from_secs(1);

/// What the clock and the PipeWire thread share.
pub(super) struct Shared {
	/// The sink's samples, in the session's capture layout.
	pub sink: Mutex<SampleRing>,
	/// The client's microphone, mono.
	pub microphone: Mutex<SampleRing>,
	/// The application that records from the microphone, if one does.
	pub recording: Mutex<Option<String>>,
}

/// What the session tells the PipeWire thread.
enum Command {
	/// Create the sink again with these channels.
	Channels(AudioChannels),
	Quit,
}

/// The PipeWire thread. Dropping it stops the client and the daemons.
pub(super) struct ClientThread {
	commands: pw::channel::Sender<Command>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl ClientThread {
	/// Start the daemons and the client, and wait until the sink (and the microphone) are the
	/// defaults. On an error, everything that started is stopped again.
	pub fn spawn(
		layout: Layout,
		channels: AudioChannels,
		microphone: bool,
		shared: Arc<Shared>,
		stop: ShutdownManager<SessionShutdownReason>,
		timeout: Duration,
	) -> Result<Self, String> {
		let (commands, commands_rx) = pw::channel::channel();
		let (ready_tx, ready_rx) = mpsc::channel();
		let thread = std::thread::Builder::new()
			.name("pipewire".to_string())
			.spawn(move || run(layout, channels, microphone, shared, stop, commands_rx, ready_tx))
			.map_err(|e| format!("cannot start the PipeWire thread: {e}"))?;
		let client = Self {
			commands,
			thread: Some(thread),
		};
		match ready_rx.recv_timeout(timeout) {
			Ok(Ok(())) => Ok(client),
			Ok(Err(e)) => Err(e),
			Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
				"WirePlumber did not make Moonshine's sink the default in {} s",
				timeout.as_secs()
			)),
			Err(mpsc::RecvTimeoutError::Disconnected) => Err("the PipeWire thread stopped".to_string()),
		}
	}

	/// Create the sink again with `channels`, when they changed.
	pub fn set_channels(&self, channels: AudioChannels) {
		let _ = self.commands.send(Command::Channels(channels));
	}
}

impl Drop for ClientThread {
	fn drop(&mut self) {
		let _ = self.commands.send(Command::Quit);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// The registry's nodes and links, for "who records from the microphone".
#[derive(Default)]
struct Graph {
	/// A node's name and its application's name.
	nodes: HashMap<u32, (String, Option<String>)>,
	/// A link's output and input nodes.
	links: HashMap<u32, (u32, u32)>,
	/// The default sink and source, as WirePlumber sets them (JSON, such as `{"name":"moonshine"}`).
	default_sink: Option<String>,
	default_source: Option<String>,
}

impl Graph {
	/// The application that records from the microphone: the input of a link from it.
	fn recording(&self) -> Option<String> {
		self.links.values().find_map(|(output, input)| {
			let (name, _) = self.nodes.get(output)?;
			if name != SOURCE_NAME {
				return None;
			}
			let (input_name, application) = self.nodes.get(input)?;
			Some(application.clone().unwrap_or_else(|| input_name.clone()))
		})
	}

	fn is_default(value: &Option<String>, name: &str) -> bool {
		value
			.as_deref()
			.is_some_and(|value| value.contains(&format!("\"{name}\"")))
	}

	fn ready(&self, microphone: bool) -> bool {
		Self::is_default(&self.default_sink, SINK_NAME)
			&& (!microphone || Self::is_default(&self.default_source, SOURCE_NAME))
	}
}

pub(crate) fn init() {
	static INIT: Once = Once::new();
	INIT.call_once(pw::init);
}

#[allow(clippy::too_many_arguments)]
fn run(
	layout: Layout,
	channels: AudioChannels,
	microphone: bool,
	shared: Arc<Shared>,
	stop: ShutdownManager<SessionShutdownReason>,
	commands: pw::channel::Receiver<Command>,
	ready_tx: mpsc::Sender<Result<(), String>>,
) {
	// The daemons stop when this thread ends (PR_SET_PDEATHSIG), and when they drop.
	let daemons = match Daemons::start(&layout) {
		Ok(daemons) => Rc::new(RefCell::new(daemons)),
		Err(e) => {
			let _ = ready_tx.send(Err(e));
			return;
		},
	};
	if let Err(e) = serve(
		&layout, channels, microphone, &shared, &stop, commands, &ready_tx, &daemons,
	) {
		// Before the sink was ready, the error goes to the session, which then does not start.
		if ready_tx.send(Err(e.clone())).is_err() {
			tracing::error!("Moonshine's PipeWire stopped: {e}");
			let _ = stop.trigger_shutdown(SessionShutdownReason::AudioServerStopped);
		}
	}
	drop(daemons);
}

#[allow(clippy::too_many_arguments)]
fn serve(
	layout: &Layout,
	channels: AudioChannels,
	microphone: bool,
	shared: &Arc<Shared>,
	stop: &ShutdownManager<SessionShutdownReason>,
	commands: pw::channel::Receiver<Command>,
	ready_tx: &mpsc::Sender<Result<(), String>>,
	daemons: &Rc<RefCell<Daemons>>,
) -> Result<(), String> {
	init();
	let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("cannot create a main loop: {e}"))?;
	let context = pw::context::ContextRc::new(&main_loop, None).map_err(|e| format!("cannot create a context: {e}"))?;
	let core = context
		.connect_rc(Some(properties! {
			*pw::keys::REMOTE_NAME => layout.socket().display().to_string(),
			*pw::keys::APP_NAME => "Moonshine",
		}))
		.map_err(|e| format!("cannot connect to {}: {e}", layout.socket().display()))?;

	// The error that stopped the loop.
	let failure: Rc<RefCell<Option<String>>> = Rc::default();
	let ready = Rc::new(std::cell::Cell::new(false));

	let _core_listener = core
		.add_listener_local()
		.error({
			let main_loop = main_loop.downgrade();
			let failure = failure.clone();
			move |id, _seq, _res, message| {
				if id == pw::core::PW_ID_CORE {
					failure
						.borrow_mut()
						.get_or_insert_with(|| format!("PipeWire: {message}"));
					if let Some(main_loop) = main_loop.upgrade() {
						main_loop.quit();
					}
				} else {
					tracing::debug!("PipeWire error on object {id}: {message}");
				}
			}
		})
		.register();

	// The registry: the nodes and links, and the default sink and source.
	let graph: Rc<RefCell<Graph>> = Rc::default();
	let registry = core
		.get_registry_rc()
		.map_err(|e| format!("cannot get the registry: {e}"))?;
	let metadata: Rc<RefCell<Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>> = Rc::default();
	let update = {
		let graph = graph.clone();
		let shared = shared.clone();
		let ready = ready.clone();
		let ready_tx = ready_tx.clone();
		move || {
			let graph = graph.borrow();
			*shared.recording.lock().unwrap() = graph.recording();
			if !ready.get() && graph.ready(microphone) {
				ready.set(true);
				let _ = ready_tx.send(Ok(()));
			}
		}
	};
	let update = Rc::new(update);
	let _registry_listener = registry
		.add_listener_local()
		.global({
			let graph = graph.clone();
			let registry = registry.downgrade();
			let metadata = metadata.clone();
			let update = update.clone();
			move |global| {
				let props = global.props;
				let get = |key: &str| props.and_then(|props| props.get(key)).map(str::to_string);
				match global.type_ {
					pw::types::ObjectType::Node => {
						let name = get("node.name").unwrap_or_default();
						graph
							.borrow_mut()
							.nodes
							.insert(global.id, (name, get("application.name")));
					},
					pw::types::ObjectType::Link => {
						let node = |key: &str| get(key).and_then(|id| id.parse().ok());
						if let (Some(output), Some(input)) = (node("link.output.node"), node("link.input.node")) {
							graph.borrow_mut().links.insert(global.id, (output, input));
						}
					},
					pw::types::ObjectType::Metadata if get("metadata.name").as_deref() == Some("default") => {
						let Some(registry) = registry.upgrade() else { return };
						let Ok(proxy) = registry.bind::<pw::metadata::Metadata, _>(global) else {
							return;
						};
						let listener = proxy
							.add_listener_local()
							.property({
								let graph = graph.clone();
								let update = update.clone();
								move |subject, key, _type, value| {
									if subject == pw::core::PW_ID_CORE {
										let mut graph = graph.borrow_mut();
										match key {
											Some("default.audio.sink") => {
												graph.default_sink = value.map(str::to_string)
											},
											Some("default.audio.source") => {
												graph.default_source = value.map(str::to_string)
											},
											_ => return 0,
										}
										drop(graph);
										update();
									}
									0
								}
							})
							.register();
						*metadata.borrow_mut() = Some((proxy, listener));
					},
					_ => return,
				}
				update();
			}
		})
		.global_remove({
			let graph = graph.clone();
			let update = update.clone();
			move |id| {
				let mut graph = graph.borrow_mut();
				let removed = graph.nodes.remove(&id).is_some() || graph.links.remove(&id).is_some();
				drop(graph);
				if removed {
					update();
				}
			}
		})
		.register();

	let sink = Rc::new(RefCell::new(Some(
		sink_stream(&core, channels, shared.clone()).map_err(|e| format!("cannot create the sink: {e}"))?,
	)));
	let _source = match microphone {
		true => Some(source_stream(&core, shared.clone()).map_err(|e| format!("cannot create the microphone: {e}"))?),
		false => None,
	};

	let _commands = commands.attach(main_loop.loop_(), {
		let main_loop = main_loop.downgrade();
		let core = core.clone();
		let shared = shared.clone();
		let sink = sink.clone();
		let failure = failure.clone();
		move |command| match command {
			Command::Channels(channels) => {
				let current = sink.borrow().as_ref().map(|(_, _, channels)| *channels);
				if current == Some(channels) {
					return;
				}
				tracing::info!("Moonshine's PipeWire sink now has {} channels.", channels as u8);
				// The old stream goes first: the new one takes its name.
				sink.borrow_mut().take();
				match sink_stream(&core, channels, shared.clone()) {
					Ok(stream) => *sink.borrow_mut() = Some(stream),
					Err(e) => {
						failure
							.borrow_mut()
							.get_or_insert_with(|| format!("cannot create the sink: {e}"));
						if let Some(main_loop) = main_loop.upgrade() {
							main_loop.quit();
						}
					},
				}
			},
			Command::Quit => {
				if let Some(main_loop) = main_loop.upgrade() {
					main_loop.quit();
				}
			},
		}
	});

	let daemon_check = main_loop.loop_().add_timer({
		let main_loop = main_loop.downgrade();
		let daemons = daemons.clone();
		let failure = failure.clone();
		move |_| {
			if let Some(exited) = daemons.borrow_mut().exited() {
				failure.borrow_mut().get_or_insert(exited);
				if let Some(main_loop) = main_loop.upgrade() {
					main_loop.quit();
				}
			}
		}
	});
	daemon_check.update_timer(Some(DAEMON_CHECK), Some(DAEMON_CHECK));

	main_loop.run();

	if stop.is_shutdown_triggered() {
		return Ok(());
	}
	match failure.borrow_mut().take() {
		Some(failure) => Err(failure),
		None => Ok(()),
	}
}

/// A stream, its listener and the channels it has.
type SinkStream = (
	pw::stream::StreamRc,
	pw::stream::StreamListener<Vec<f32>>,
	AudioChannels,
);

/// The SPA positions of `channels`, in the order of the Opus channel mappings.
pub(crate) fn positions(channels: AudioChannels) -> &'static [u32] {
	use spa::sys::*;
	match channels {
		AudioChannels::Stereo => &[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR],
		AudioChannels::Surround51 => &[
			SPA_AUDIO_CHANNEL_FL,
			SPA_AUDIO_CHANNEL_FR,
			SPA_AUDIO_CHANNEL_FC,
			SPA_AUDIO_CHANNEL_LFE,
			SPA_AUDIO_CHANNEL_RL,
			SPA_AUDIO_CHANNEL_RR,
		],
		AudioChannels::Surround71 => &[
			SPA_AUDIO_CHANNEL_FL,
			SPA_AUDIO_CHANNEL_FR,
			SPA_AUDIO_CHANNEL_FC,
			SPA_AUDIO_CHANNEL_LFE,
			SPA_AUDIO_CHANNEL_RL,
			SPA_AUDIO_CHANNEL_RR,
			SPA_AUDIO_CHANNEL_SL,
			SPA_AUDIO_CHANNEL_SR,
		],
		AudioChannels::Surround714 => &[
			SPA_AUDIO_CHANNEL_FL,
			SPA_AUDIO_CHANNEL_FR,
			SPA_AUDIO_CHANNEL_FC,
			SPA_AUDIO_CHANNEL_LFE,
			SPA_AUDIO_CHANNEL_RL,
			SPA_AUDIO_CHANNEL_RR,
			SPA_AUDIO_CHANNEL_SL,
			SPA_AUDIO_CHANNEL_SR,
			SPA_AUDIO_CHANNEL_TFL,
			SPA_AUDIO_CHANNEL_TFR,
			SPA_AUDIO_CHANNEL_TRL,
			SPA_AUDIO_CHANNEL_TRR,
		],
	}
}

/// The `audio.position` property: `FL,FR,…`.
fn position_names(channels: AudioChannels) -> &'static str {
	match channels {
		AudioChannels::Stereo => "FL,FR",
		AudioChannels::Surround51 => "FL,FR,FC,LFE,RL,RR",
		AudioChannels::Surround71 => "FL,FR,FC,LFE,RL,RR,SL,SR",
		AudioChannels::Surround714 => "FL,FR,FC,LFE,RL,RR,SL,SR,TFL,TFR,TRL,TRR",
	}
}

/// The format: interleaved 32-bit floats at the sink's rate.
pub(crate) fn format_pod(positions: &[u32]) -> Vec<u8> {
	let mut info = spa::param::audio::AudioInfoRaw::new();
	info.set_format(spa::param::audio::AudioFormat::F32LE);
	info.set_rate(SINK_SAMPLE_RATE);
	info.set_channels(positions.len() as u32);
	let mut position = [0; spa::param::audio::MAX_CHANNELS];
	position[..positions.len()].copy_from_slice(positions);
	info.set_position(position);
	spa::pod::serialize::PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&spa::pod::Value::Object(spa::pod::Object {
			type_: spa::sys::SPA_TYPE_OBJECT_Format,
			id: spa::sys::SPA_PARAM_EnumFormat,
			properties: info.into(),
		}),
	)
	.expect("an audio format always serializes")
	.0
	.into_inner()
}

fn sink_stream(core: &pw::core::CoreRc, channels: AudioChannels, shared: Arc<Shared>) -> Result<SinkStream, pw::Error> {
	let count = channels as u8 as usize;
	{
		let mut ring = shared.sink.lock().unwrap();
		ring.reset(count);
	}
	let stream = pw::stream::StreamRc::new(
		core.clone(),
		SINK_NAME,
		properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_CLASS => "Audio/Sink",
			*pw::keys::NODE_NAME => SINK_NAME,
			*pw::keys::NODE_DESCRIPTION => "Moonshine",
			*pw::keys::NODE_LATENCY => format!("{QUANTUM}/{SINK_SAMPLE_RATE}"),
			*pw::keys::AUDIO_CHANNELS => count.to_string(),
			"audio.position" => position_names(channels),
			"priority.session" => "2000",
		},
	)?;
	let listener = stream
		.add_local_listener_with_user_data(Vec::<f32>::new())
		.process(move |stream, samples| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let size = data.chunk().size() as usize;
			let offset = data.chunk().offset() as usize;
			let Some(bytes) = data.data() else { return };
			let Some(bytes) = bytes.get(offset..offset + size) else {
				return;
			};
			samples.clear();
			samples.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
			let mut ring = shared.sink.lock().unwrap();
			if ring.channels() == count {
				ring.push(samples);
			}
		})
		.register()?;
	let format = format_pod(positions(channels));
	let mut params = [spa::pod::Pod::from_bytes(&format).expect("the format is a pod")];
	stream.connect(
		spa::utils::Direction::Input,
		None,
		pw::stream::StreamFlags::MAP_BUFFERS,
		&mut params,
	)?;
	Ok((stream, listener, channels))
}

fn source_stream(
	core: &pw::core::CoreRc,
	shared: Arc<Shared>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<Vec<f32>>), pw::Error> {
	let stream = pw::stream::StreamRc::new(
		core.clone(),
		SOURCE_NAME,
		properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Playback",
			*pw::keys::MEDIA_CLASS => "Audio/Source",
			*pw::keys::NODE_NAME => SOURCE_NAME,
			*pw::keys::NODE_DESCRIPTION => "Moonshine client microphone",
			*pw::keys::NODE_LATENCY => format!("{QUANTUM}/{SINK_SAMPLE_RATE}"),
			*pw::keys::AUDIO_CHANNELS => "1",
			"audio.position" => "MONO",
			"priority.session" => "2000",
		},
	)?;
	let listener = stream
		.add_local_listener_with_user_data(Vec::<f32>::new())
		.process(move |stream, samples| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let requested = buffer.requested() as usize;
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let Some(bytes) = data.data() else { return };
			let capacity = bytes.len() / 4;
			let frames = if requested == 0 {
				capacity.min(QUANTUM as usize)
			} else {
				requested.min(capacity)
			};
			samples.resize(frames, 0.0);
			shared.microphone.lock().unwrap().pop(samples);
			for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
				out.copy_from_slice(&sample.to_le_bytes());
			}
			let chunk = data.chunk_mut();
			*chunk.offset_mut() = 0;
			*chunk.stride_mut() = 4;
			*chunk.size_mut() = (frames * 4) as u32;
		})
		.register()?;
	let format = format_pod(&[spa::sys::SPA_AUDIO_CHANNEL_MONO]);
	let mut params = [spa::pod::Pod::from_bytes(&format).expect("the format is a pod")];
	stream.connect(
		spa::utils::Direction::Output,
		None,
		pw::stream::StreamFlags::MAP_BUFFERS,
		&mut params,
	)?;
	Ok((stream, listener))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_positions_follow_the_channel_maps() {
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			assert_eq!(positions(channels).len(), channels as usize);
			assert_eq!(position_names(channels).split(',').count(), channels as usize);
		}
	}

	#[test]
	fn the_recording_application_is_the_input_of_a_link_from_the_microphone() {
		let mut graph = Graph::default();
		graph.nodes.insert(1, (SOURCE_NAME.into(), None));
		graph.nodes.insert(2, ("discord-input".into(), Some("Discord".into())));
		graph.nodes.insert(3, (SINK_NAME.into(), None));
		graph.nodes.insert(4, ("game".into(), None));
		graph.links.insert(10, (4, 3));
		assert_eq!(graph.recording(), None);
		graph.links.insert(11, (1, 2));
		assert_eq!(graph.recording(), Some("Discord".into()));
	}

	#[test]
	fn the_sink_and_microphone_must_be_the_defaults() {
		let mut graph = Graph::default();
		assert!(!graph.ready(false));
		graph.default_sink = Some(r#"{ "name": "moonshine" }"#.into());
		assert!(graph.ready(false));
		assert!(!graph.ready(true));
		graph.default_source = Some(r#"{ "name": "moonshine-microphone" }"#.into());
		assert!(graph.ready(true));
	}
}
