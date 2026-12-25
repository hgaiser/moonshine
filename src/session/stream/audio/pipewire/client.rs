//! Moonshine's side of the session's PipeWire: the sink, the microphone and the audio clock.
//!
//! - The sink is a capture stream with `media.class = Audio/Sink`. WirePlumber makes it the
//!   default sink, and links the applications' playback streams to it.
//! - The sink is also the graph's driver: Moonshine's clock (a timer on this thread, one tick per
//!   audio packet) starts each graph cycle, with a quantum of one tick. The cycle's mix goes to the
//!   encoder as one frame. So the session has one clock, as with a sound card, and no buffer
//!   between PipeWire and the encoder. A tick without a cycle (no application plays) sends silence.
//! - The microphone is a playback stream with `media.class = Audio/Source`. WirePlumber makes it
//!   the default source. Each tick gives it one tick of the client's microphone.
//! - An application records while the microphone stream runs (an application reads from it). The
//!   registry names that application. Then the client opens its microphone.
//!
//! One thread runs the daemons and this client. Moonshine connects by the socket's path: its own
//! `$XDG_RUNTIME_DIR` is the desktop's, so a default connection would create the sink on the
//! desktop's PipeWire.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Once, mpsc};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;

use super::daemon::{Daemons, Layout};
use super::ring::SampleRing;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::audio::microphone::{MICROPHONE_RATE, Microphone};
use crate::session::stream::audio::tee::AudioTee;
use crate::session::stream::audio::{AudioChannels, AudioFrame, DEFAULT_CLOCK_RATE_HZ, SINK_SAMPLE_RATE};

/// The sink's node name. The default sink in the session's metadata names it.
pub(super) const SINK_NAME: &str = "moonshine";

/// The microphone's node name.
pub(super) const SOURCE_NAME: &str = "moonshine-microphone";

/// The microphone's quantum: 5 ms. It runs on PipeWire's timer, not on Moonshine's clock.
const SOURCE_QUANTUM: usize = 240;

/// How often the thread checks that the daemons still run.
const DAEMON_CHECK: Duration = Duration::from_secs(1);

/// The session's audio, from the stream's start: where the frames go.
pub(super) struct Output {
	pub channels: AudioChannels,
	pub packet_duration_ms: u32,
	pub frame_tx: crossbeam_channel::Sender<AudioFrame>,
	pub frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	pub tee: AudioTee,
	pub microphone: Option<Microphone>,
}

/// What the session tells the PipeWire thread.
enum Command {
	/// The stream started: send the frames to the encoder.
	Run(Box<Output>),
	Quit,
}

/// The PipeWire thread. Dropping it stops the client and the daemons, unless it runs the session's
/// audio: then it stops with the session.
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
		stop: ShutdownManager<SessionShutdownReason>,
		timeout: Duration,
	) -> Result<Self, String> {
		let (commands, commands_rx) = pw::channel::channel();
		let (ready_tx, ready_rx) = mpsc::channel();
		let thread = std::thread::Builder::new()
			.name("pipewire".to_string())
			.spawn(move || run(layout, channels, microphone, stop, commands_rx, ready_tx))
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

	/// Send the session's audio to `output`. The thread then runs until the session stops.
	pub fn run(mut self, output: Output) -> Result<(), String> {
		self.commands
			.send(Command::Run(Box::new(output)))
			.map_err(|_| "the PipeWire thread stopped".to_string())?;
		// Detached: the thread stops when the session stops.
		self.thread.take();
		Ok(())
	}
}

impl Drop for ClientThread {
	fn drop(&mut self) {
		if let Some(thread) = self.thread.take() {
			let _ = self.commands.send(Command::Quit);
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

/// Whether the client's microphone is wanted, and for which application: only while the
/// microphone stream runs (an application reads from it, and is not paused).
fn wanted(streaming: bool, linked: Option<String>) -> Option<String> {
	streaming.then(|| linked.unwrap_or_else(|| "An application".to_string()))
}

/// The ticks per second for `packet_duration_ms`.
fn clock_rate_hz(packet_duration_ms: u32) -> u32 {
	match packet_duration_ms {
		5 | 10 => 1000 / packet_duration_ms,
		_ => DEFAULT_CLOCK_RATE_HZ,
	}
}

/// The frames that the encoders get: one per tick.
struct Frames {
	output: Output,
	/// The samples of one tick, in all channels.
	samples: usize,
	/// Samples of a cycle that did not fill a frame (when the quantum is not one tick).
	pending: Vec<f32>,
	spare: Option<AudioFrame>,
	epoch: Instant,
	/// A frame went out since the last tick.
	sent: bool,
	/// The encoder is gone.
	closed: bool,
}

impl Frames {
	fn new(output: Output) -> Self {
		let samples = (SINK_SAMPLE_RATE / clock_rate_hz(output.packet_duration_ms)) as usize * output.channels as usize;
		Self {
			output,
			samples,
			pending: Vec::with_capacity(samples * 2),
			spare: None,
			epoch: Instant::now(),
			sent: false,
			closed: false,
		}
	}

	/// A cycle's mix.
	fn push(&mut self, samples: &[f32]) {
		self.pending.extend_from_slice(samples);
		while self.pending.len() >= self.samples {
			let mut frame = self.frame();
			frame.buf.copy_from_slice(&self.pending[..self.samples]);
			self.pending.drain(..self.samples);
			self.send(frame);
		}
		// Never more than a frame waits: the oldest samples go.
		if self.pending.len() > self.samples {
			let excess = self.pending.len() - self.samples;
			self.pending.drain(..excess);
		}
	}

	/// A tick: silence, when no cycle sent a frame since the last tick.
	fn tick(&mut self) {
		if !self.sent {
			let mut frame = self.frame();
			frame.buf.fill(0.0);
			self.send(frame);
		}
		self.sent = false;
	}

	fn frame(&mut self) -> AudioFrame {
		let mut frame = self
			.output
			.frame_recycle_rx
			.try_recv()
			.ok()
			.or_else(|| self.spare.take())
			.unwrap_or(AudioFrame {
				buf: Vec::new(),
				capture_ts_ms: 0,
			});
		frame.buf.resize(self.samples, 0.0);
		frame
	}

	fn send(&mut self, mut frame: AudioFrame) {
		frame.capture_ts_ms = self.epoch.elapsed().as_millis() as u64;
		self.sent = true;
		// The guests' encoders get a copy first; the owner's gets the frame itself.
		self.output.tee.copy(&frame);
		match self.output.frame_tx.try_send(frame) {
			Ok(()) => {},
			Err(crossbeam_channel::TrySendError::Full(frame)) => self.spare = Some(frame),
			Err(crossbeam_channel::TrySendError::Disconnected(_)) => self.closed = true,
		}
	}
}

pub(crate) fn init() {
	static INIT: Once = Once::new();
	INIT.call_once(pw::init);
}

fn run(
	layout: Layout,
	channels: AudioChannels,
	microphone: bool,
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
	if let Err(e) = serve(&layout, channels, microphone, &stop, commands, &ready_tx, &daemons) {
		// Before the sink was ready, the error goes to the session, which then does not start.
		if ready_tx.send(Err(e.clone())).is_err() {
			tracing::error!("Moonshine's PipeWire stopped: {e}");
			let _ = stop.trigger_shutdown(SessionShutdownReason::AudioServerStopped);
		}
	}
	tracing::debug!("Moonshine's PipeWire stopped.");
	drop(daemons);
}

/// The loop's state that the callbacks share. All of it lives on the PipeWire thread.
struct State {
	core: pw::core::CoreRc,
	/// The sink, and the samples of one tick it was created for.
	sink: RefCell<Option<SinkStream>>,
	frames: RefCell<Option<Frames>>,
	microphone: RefCell<Option<Microphone>>,
	microphone_ring: RefCell<SampleRing>,
	/// The microphone stream runs.
	microphone_streaming: Cell<bool>,
	/// The clock's ticks per second: the timer of this rate ticks, the other one does nothing.
	clock_hz: Cell<u32>,
	/// The application linked to the microphone.
	microphone_linked: RefCell<Option<String>>,
	failure: RefCell<Option<String>>,
}

impl State {
	fn fail(&self, main_loop: &pw::main_loop::MainLoopWeak, failure: String) {
		self.failure.borrow_mut().get_or_insert(failure);
		if let Some(main_loop) = main_loop.upgrade() {
			main_loop.quit();
		}
	}
}

#[allow(clippy::too_many_arguments)]
fn serve(
	layout: &Layout,
	channels: AudioChannels,
	microphone: bool,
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

	let default_tick = (SINK_SAMPLE_RATE / DEFAULT_CLOCK_RATE_HZ) as usize;
	let state = Rc::new(State {
		core: core.clone(),
		sink: RefCell::new(None),
		frames: RefCell::new(None),
		microphone: RefCell::new(None),
		microphone_ring: RefCell::new(SampleRing::new(
			1,
			default_tick + SOURCE_QUANTUM,
			default_tick * 4 + SOURCE_QUANTUM,
		)),
		microphone_streaming: Cell::new(false),
		clock_hz: Cell::new(DEFAULT_CLOCK_RATE_HZ),
		microphone_linked: RefCell::new(None),
		failure: RefCell::new(None),
	});
	let ready = Rc::new(Cell::new(false));

	let _core_listener = core
		.add_listener_local()
		.error({
			let main_loop = main_loop.downgrade();
			let state = state.clone();
			move |id, _seq, _res, message| {
				if id == pw::core::PW_ID_CORE {
					state.fail(&main_loop, format!("PipeWire: {message}"));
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
		let state = state.clone();
		let ready = ready.clone();
		let ready_tx = ready_tx.clone();
		move || {
			let graph = graph.borrow();
			*state.microphone_linked.borrow_mut() = graph.recording();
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

	*state.sink.borrow_mut() =
		Some(sink_stream(&state, channels, default_tick).map_err(|e| format!("cannot create the sink: {e}"))?);
	let _source = match microphone {
		true => Some(source_stream(&state).map_err(|e| format!("cannot create the microphone: {e}"))?),
		false => None,
	};

	// Moonshine's clock. It runs from the start, so that an application that plays before the
	// stream starts is not stuck: its sound goes nowhere until then. One timer for each packet
	// duration: the stream's start picks one.
	let tick = |hz: u32| {
		let main_loop = main_loop.downgrade();
		let state = state.clone();
		let stop = stop.clone();
		move |_| {
			if state.clock_hz.get() != hz {
				return;
			}
			if stop.is_shutdown_triggered() || state.frames.borrow().as_ref().is_some_and(|f| f.closed) {
				if let Some(main_loop) = main_loop.upgrade() {
					main_loop.quit();
				}
				return;
			}
			if let Some(frames) = state.frames.borrow_mut().as_mut() {
				frames.tick();
			}
			if let Some(microphone) = state.microphone.borrow_mut().as_mut() {
				let mut samples = vec![0.0; (MICROPHONE_RATE / hz) as usize];
				microphone.read(&mut samples);
				state.microphone_ring.borrow_mut().push(&samples);
				microphone.set_wanted(wanted(
					state.microphone_streaming.get(),
					state.microphone_linked.borrow().clone(),
				));
			}
			// One graph cycle. It fails while no application is linked: the stream does not run.
			if let Some((stream, _, _, _)) = state.sink.borrow().as_ref() {
				let _ = stream.trigger_process();
			}
		}
	};
	let period = |hz: u32| Duration::from_nanos(1_000_000_000 / u64::from(hz));
	let clocks: Vec<_> = [200, 100]
		.into_iter()
		.map(|hz| {
			let timer = main_loop.loop_().add_timer(tick(hz));
			timer.update_timer(Some(period(hz)), Some(period(hz)));
			timer
		})
		.collect();

	let _commands = commands.attach(main_loop.loop_(), {
		let main_loop = main_loop.downgrade();
		let state = state.clone();
		move |command| match command {
			Command::Run(output) => {
				let hz = clock_rate_hz(output.packet_duration_ms);
				let tick = (SINK_SAMPLE_RATE / hz) as usize;
				let channels = output.channels;
				let current = state.sink.borrow().as_ref().map(|(_, _, c, t)| (*c, *t));
				if current != Some((channels, tick)) {
					tracing::info!(
						"Moonshine's PipeWire sink now has {} channels and {tick} frames per tick.",
						channels as u8
					);
					// The old stream goes first: the new one takes its name.
					state.sink.borrow_mut().take();
					match sink_stream(&state, channels, tick) {
						Ok(stream) => *state.sink.borrow_mut() = Some(stream),
						Err(e) => {
							state.fail(&main_loop, format!("cannot create the sink: {e}"));
							return;
						},
					}
				}
				let microphone_tick = (MICROPHONE_RATE / hz) as usize;
				state
					.microphone_ring
					.borrow_mut()
					.set_limits(microphone_tick + SOURCE_QUANTUM, microphone_tick * 4 + SOURCE_QUANTUM);
				let mut output = *output;
				*state.microphone.borrow_mut() = output.microphone.take();
				*state.frames.borrow_mut() = Some(Frames::new(output));
				state.clock_hz.set(hz);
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
		let state = state.clone();
		move |_| {
			if let Some(exited) = daemons.borrow_mut().exited() {
				state.fail(&main_loop, exited);
			}
		}
	});
	daemon_check.update_timer(Some(DAEMON_CHECK), Some(DAEMON_CHECK));

	main_loop.run();
	drop(clocks);

	// The streams go before the core.
	state.sink.borrow_mut().take();
	if stop.is_shutdown_triggered() {
		return Ok(());
	}
	match state.failure.borrow_mut().take() {
		Some(failure) => Err(failure),
		None => Ok(()),
	}
}

/// The sink, its listener, its channels and its frames per tick.
type SinkStream = (
	pw::stream::StreamRc,
	pw::stream::StreamListener<Vec<f32>>,
	AudioChannels,
	usize,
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

/// The sink: the graph's driver, with a quantum of `tick` frames. Each cycle's mix goes to the
/// encoder.
fn sink_stream(state: &Rc<State>, channels: AudioChannels, tick: usize) -> Result<SinkStream, pw::Error> {
	let count = channels as u8 as usize;
	let stream = pw::stream::StreamRc::new(
		state.core.clone(),
		SINK_NAME,
		properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_CLASS => "Audio/Sink",
			*pw::keys::NODE_NAME => SINK_NAME,
			*pw::keys::NODE_DESCRIPTION => "Moonshine",
			*pw::keys::NODE_LATENCY => format!("{tick}/{SINK_SAMPLE_RATE}"),
			"node.force-quantum" => tick.to_string(),
			"node.force-rate" => SINK_SAMPLE_RATE.to_string(),
			// Above PipeWire's own timer (20000), so that it drives the applications linked to it.
			"priority.driver" => "30000",
			*pw::keys::AUDIO_CHANNELS => count.to_string(),
			"audio.position" => position_names(channels),
			"priority.session" => "2000",
		},
	)?;
	let weak = Rc::downgrade(state);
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
			let Some(state) = weak.upgrade() else { return };
			if let Some(frames) = state.frames.borrow_mut().as_mut()
				&& frames.output.channels == channels
			{
				frames.push(samples);
			}
		})
		.register()?;
	let format = format_pod(positions(channels));
	let mut params = [spa::pod::Pod::from_bytes(&format).expect("the format is a pod")];
	stream.connect(
		spa::utils::Direction::Input,
		None,
		pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::DRIVER,
		&mut params,
	)?;
	Ok((stream, listener, channels, tick))
}

/// The microphone: it plays the client's microphone from the ring that the clock fills.
fn source_stream(state: &Rc<State>) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<Vec<f32>>), pw::Error> {
	let stream = pw::stream::StreamRc::new(
		state.core.clone(),
		SOURCE_NAME,
		properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Playback",
			*pw::keys::MEDIA_CLASS => "Audio/Source",
			*pw::keys::NODE_NAME => SOURCE_NAME,
			*pw::keys::NODE_DESCRIPTION => "Moonshine client microphone",
			*pw::keys::NODE_LATENCY => format!("{SOURCE_QUANTUM}/{SINK_SAMPLE_RATE}"),
			*pw::keys::AUDIO_CHANNELS => "1",
			"audio.position" => "MONO",
			// Higher than the sink's priority (2000) so WirePlumber picks the microphone over the
			// sink's monitor ports as the default audio source.
			"priority.session" => "2500",
		},
	)?;
	let process_state = Rc::downgrade(state);
	let state_changed = Rc::downgrade(state);
	let listener = stream
		.add_local_listener_with_user_data(Vec::<f32>::new())
		.state_changed(move |_, _, _old, new| {
			if let Some(state) = state_changed.upgrade() {
				state
					.microphone_streaming
					.set(matches!(new, pw::stream::StreamState::Streaming));
			}
		})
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
				capacity.min(SOURCE_QUANTUM)
			} else {
				requested.min(capacity)
			};
			samples.resize(frames, 0.0);
			match process_state.upgrade() {
				Some(state) => state.microphone_ring.borrow_mut().pop(samples),
				None => samples.fill(0.0),
			}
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
	fn the_microphone_is_wanted_only_while_its_stream_runs() {
		assert_eq!(wanted(false, Some("Discord".into())), None);
		assert_eq!(wanted(true, Some("Discord".into())).as_deref(), Some("Discord"));
		assert_eq!(wanted(true, None).as_deref(), Some("An application"));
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
