//! A browser as the client of a session, through the control panel.
//!
//! A session has one encoder. A browser attaches to the session: the video and audio sinks switch
//! to the browser's channels, and the browser's input goes to the session's input handler. When the
//! browser goes away, it detaches, and the session stays until `stream_timeout` passes without a
//! client, as it does for Moonlight. In that time, a browser can attach again (a reconnect). A
//! browser cannot take over a session that another client streams, but a Moonlight client that
//! resumes the session takes it over from the browser.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::session::manager::SessionShutdownReason;
use crate::session::stream::audio::{
	AudioChannels, AudioConfig, AudioSink, AudioStreamContext, MicrophonePacket, OpusStreamConfig,
};
use crate::session::stream::control::FeedbackCommand;
use crate::session::stream::control::extension::Extensions;
use crate::session::stream::control::stream_requests::StreamRequests;
use crate::session::stream::video::{
	EncodedFrame, VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoSink, VideoStreamContext,
};
use crate::session::{ActiveSession, SessionContext, SessionControls, SessionKeys};

/// The WAVE channel mask of a layout, as Moonlight sends it.
fn channel_mask(channels: AudioChannels) -> u32 {
	match channels {
		AudioChannels::Stereo => 0x3,
		AudioChannels::Surround51 => 0x3f,
		AudioChannels::Surround71 => 0x63f,
		AudioChannels::Surround714 => 0x2d63f,
	}
}

/// A browser's request to stream.
pub struct BrowserStreamRequest {
	pub application: crate::session::application::ApplicationConfig,
	/// The application's ID, as Moonlight knows it.
	pub application_id: i32,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	/// Video bitrate in bits per second.
	pub bitrate: usize,
	/// The codecs that both the browser and this computer support, best first.
	pub codecs: Vec<VideoFormat>,
	/// The same, in 10 bits (for HDR).
	pub codecs_10bit: Vec<VideoFormat>,
	/// Whether a new session streams HDR.
	pub hdr: bool,
	/// Whether a new PyroWave session keeps full chroma (4:4:4). The other codecs stream 4:2:0.
	pub yuv444: bool,
	/// The audio channels for a new session.
	pub audio_channels: AudioChannels,
}

impl BrowserStreamRequest {
	/// A new session for the browser.
	pub(super) fn session_context(&self) -> SessionContext {
		// The browser's connection is encrypted already, so these keys only fill the context.
		let mut key = vec![0u8; 16];
		let mut key_id = [0u8; 8];
		rsa::rand_core::RngCore::fill_bytes(&mut rsa::rand_core::OsRng, &mut key);
		rsa::rand_core::RngCore::fill_bytes(&mut rsa::rand_core::OsRng, &mut key_id);

		SessionContext {
			application: self.application.clone(),
			application_id: self.application_id,
			resolution: (self.width, self.height),
			refresh_rate: self.fps,
			refresh_rate_millihz: self.fps * 1000,
			keys: SessionKeys::new(key, i64::from_le_bytes(key_id) & 0x7fff_ffff),
			audio_channels: self.audio_channels,
			audio_channel_mask: channel_mask(self.audio_channels),
			surround_params: None,
			hdr: self.hdr,
			gamepads: 0,
			extensions: Default::default(),
		}
	}

	/// The streams of a new session, or why the browser cannot have one.
	pub(super) fn streams(&self) -> Result<(VideoStreamContext, AudioStreamContext), String> {
		let codecs = if self.hdr { &self.codecs_10bit } else { &self.codecs };
		let video_format = *codecs
			.first()
			.ok_or_else(|| "The browser can decode none of the codecs of this computer.".to_string())?;

		// What a browser does not have stays at the default: HDR other than PQ, the host's own FEC
		// share, a paced link and a display calibration.
		let video = VideoStreamContext {
			width: self.width,
			height: self.height,
			fps: self.fps,
			fps_millihz: self.fps * 1000,
			// Moonlight's default, for a Moonlight client that takes the session over.
			packet_size: 1392,
			bitrate: self.bitrate,
			launch_bitrate_kbps: (self.bitrate / 1000) as u32,
			bitrate_limit_kbps: self.application.stream_limits.max_bitrate_kbps,
			minimum_fec_packets: 2,
			video_format,
			dynamic_range: if self.hdr {
				VideoDynamicRange::Hdr
			} else {
				VideoDynamicRange::Sdr
			},
			chroma_sampling_type: if self.yuv444 && video_format == VideoFormat::PyroWave {
				VideoChromaSampling::Yuv444
			} else {
				VideoChromaSampling::Yuv420
			},
			// The browser recovers from a lost frame with reference frame invalidation. It sees a
			// loss later than Moonlight does (it waits for late datagrams), so it gets the most.
			max_reference_frames: crate::rtsp::MAX_REFERENCES,
			..Default::default()
		};
		let audio = AudioStreamContext {
			packet_duration_ms: 10,
			// High-quality surround packets do not fit in one datagram on every path (Tailscale's
			// MTU is 1280), so surround uses the normal quality.
			audio_config: AudioConfig::from_channels(
				self.audio_channels,
				channel_mask(self.audio_channels),
				self.audio_channels == AudioChannels::Stereo,
			),
			// A browser gets plain Opus either way; a Moonlight client that takes over asks for
			// encrypted audio (Moonlight does on a LAN), and the running encoder must match.
			encrypt_audio: true,
			..Default::default()
		};
		Ok((video, audio))
	}
}

/// What the browser sends.
#[derive(Debug)]
pub enum BrowserCommand {
	/// The browser is ready for the stream (`StartB` in GameStream).
	Start,
	/// A Moonlight input packet: the event type (`u32`, little-endian) and its payload.
	Input(Vec<u8>),
	/// The browser lost a frame and needs a key frame.
	RequestKeyFrame,
	/// The browser lost the frames from `first` (it saw frames up to `last`) and needs a
	/// frame that does not refer to them.
	InvalidateReferenceFrames { first: u32, last: u32 },
	/// An Opus packet from the browser's microphone (mono, 48 kHz), with its sequence number.
	Microphone { sequence: u32, data: Vec<u8> },
	/// The user stopped the session.
	Stop,
	/// An extension control message, as a Nightjar client sends it on the control stream.
	Control { kind: u16, body: Vec<u8> },
}

/// What the session sends to the browser, besides video and audio.
#[derive(Debug)]
pub enum BrowserEvent {
	/// A Moonlight feedback packet (rumble, LED, trigger effects).
	Feedback(Vec<u8>),
	/// The stream ended. Holds the reason, for the user.
	Ended(String),
	/// Whether an application records from the microphone: its name, or `None` when none does.
	/// Sent when the browser attaches, and on each change.
	Microphone(Option<String>),
}

/// A browser's stream of a session.
pub struct BrowserStream {
	pub video_format: VideoFormat,
	/// Whether the video is 10-bit HDR.
	pub hdr: bool,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	/// Video bitrate in bits per second.
	pub bitrate: usize,
	/// The Opus multistream layout; its mapping is in the sink's channel order (WAVE: FL FR FC LFE
	/// RL RR SL SR).
	pub audio_layout: OpusStreamConfig,
	pub audio_sample_rate: u32,
	pub video: mpsc::Receiver<EncodedFrame>,
	/// Opus packets.
	pub audio: mpsc::Receiver<Vec<u8>>,
	pub events: mpsc::Receiver<BrowserEvent>,
	/// Dropping this sender detaches the browser.
	pub commands: mpsc::Sender<BrowserCommand>,
}

/// The browser that is attached to an active session.
pub(crate) struct Attachment {
	/// Tells the browser's task that another client took over.
	detach: Arc<Notify>,
	/// False once the browser went away.
	connected: Arc<AtomicBool>,
}

/// The browser task's side of an [`Attachment`]. Marks the attachment as gone when the task ends,
/// on every path.
struct Link {
	detach: Arc<Notify>,
	connected: Arc<AtomicBool>,
}

impl Drop for Link {
	fn drop(&mut self) {
		self.connected.store(false, Ordering::Relaxed);
	}
}

/// Frames that wait for the browser's sender. Few: the pipeline drops captures instead.
const VIDEO_QUEUE: usize = 2;

/// Opus packets that wait for the browser's sender (10 ms each).
const AUDIO_QUEUE: usize = 16;

/// How often an attached browser keeps the session alive.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

impl ActiveSession {
	/// Attach a browser that can decode `codecs` (and `codecs_10bit` in 10 bits): to a session
	/// that it started, or again after the browser went away (see [`Self::browser_can_rejoin`]).
	/// A Moonlight client that still streams loses the stream.
	pub(crate) fn attach_browser(
		&mut self,
		codecs: &[VideoFormat],
		codecs_10bit: &[VideoFormat],
		bitrate: usize,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<BrowserStream, String> {
		let running = &self.resume.video;
		let (video_format, ten_bit) = (running.video_format, running.dynamic_range == VideoDynamicRange::Hdr);
		let decodable = if ten_bit { codecs_10bit } else { codecs };
		if !decodable.contains(&video_format) {
			return Err(format!(
				"The session streams {}{:?}, which this browser cannot decode. Stop the session and start it from the browser.",
				if ten_bit { "10-bit HDR " } else { "" },
				video_format
			));
		}

		let audio_codec = self.resume.audio.codec;
		if audio_codec != crate::session::stream::audio::AudioCodec::Opus {
			return Err(format!(
				"The session streams {audio_codec} audio, which a browser cannot play. Stop the session and start it from the browser."
			));
		}

		if let Some(previous) = self.browser.take() {
			previous.detach.notify_one();
		}
		let generation = self.attachment.fetch_add(1, Ordering::Relaxed) + 1;

		let (video_tx, video) = mpsc::channel(VIDEO_QUEUE);
		let (audio_tx, audio) = mpsc::channel(AUDIO_QUEUE);
		let (events_tx, events) = mpsc::channel(32);
		let (commands, commands_rx) = mpsc::channel(256);

		self.resume.clear();
		self.controls.kick_gamestream.store(true, Ordering::Relaxed);
		self.controls.keepalive.touch();
		self.controls.audio.set_sink(AudioSink::Browser(audio_tx));
		self.controls.video.set_sink(VideoSink::Browser(video_tx));

		let detach = Arc::new(Notify::new());
		let connected = Arc::new(AtomicBool::new(true));
		tokio::spawn(run_browser_client(
			commands_rx,
			events_tx,
			self.controls.clone(),
			Link {
				detach: detach.clone(),
				connected: connected.clone(),
			},
			self.attachment.clone(),
			generation,
			stop,
		));
		self.browser = Some(Attachment { detach, connected });

		tracing::info!("A browser attached to the session.");
		Ok(BrowserStream {
			video_format,
			width: self.context.resolution.0,
			height: self.context.resolution.1,
			fps: self.context.refresh_rate,
			bitrate,
			hdr: ten_bit,
			audio_layout: self.resume.audio.audio_config.stream_config.clone(),
			audio_sample_rate: 48_000,
			video,
			audio,
			events,
			commands,
		})
	}

	/// Whether a browser streamed this session last and went away: then a browser can attach
	/// again. A session that a Moonlight client streams, or that a browser still streams, has to
	/// stop first.
	pub(crate) fn browser_can_rejoin(&self) -> bool {
		self.browser
			.as_ref()
			.is_some_and(|browser| !browser.connected.load(Ordering::Relaxed))
	}

	/// A Moonlight client resumes the session: an attached browser loses the stream.
	pub(crate) fn attach_gamestream(&mut self) {
		if let Some(browser) = self.browser.take() {
			tracing::info!("A Moonlight client took over the session from the browser.");
			browser.detach.notify_one();
			self.attachment.fetch_add(1, Ordering::Relaxed);
			self.controls.audio.set_sink(AudioSink::GameStream);
			self.controls.video.set_sink(VideoSink::GameStream);
		}
	}
}

/// Drive the session for one browser until it detaches, another client takes over or the session
/// ends.
async fn run_browser_client(
	mut commands: mpsc::Receiver<BrowserCommand>,
	events: mpsc::Sender<BrowserEvent>,
	controls: SessionControls,
	link: Link,
	attachment: Arc<AtomicU64>,
	generation: u64,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	let (feedback_tx, mut feedback_rx) = mpsc::channel(16);
	// The extension messages, as on a Moonlight client's control stream; their answers go out as
	// feedback.
	let compositor = controls.input.compositor().clone();
	let mut extensions = Extensions::new(
		feedback_tx.clone(),
		controls.video.clone(),
		compositor.clone(),
		controls.input.permissions(),
		// The browser sends no display luminance.
		None,
		// Nor server commands.
		Vec::new(),
	);
	// Its bitrate and its reports about the path, which drive the session's encoder.
	let mut stream = StreamRequests::new(controls.video.clone(), feedback_tx.clone(), Some(compositor.clone()));
	let mut copies = compositor.copies();
	let mut cursor_updates = compositor.cursor_updates();
	let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
	let microphone = controls.audio.microphone().cloned();
	let mut microphone_wanted = microphone.as_ref().map(|microphone| {
		// The browser learns the current state at once: an application can record already.
		let mut wanted = microphone.wanted();
		wanted.mark_changed();
		wanted
	});

	loop {
		tokio::select! {
			_ = stop.wait_shutdown_triggered() => {
				let _ = events.try_send(BrowserEvent::Ended("The session ended.".to_string()));
				extensions.client_left();
				stream.reset();
				return;
			},
			_ = link.detach.notified() => {
				let _ = events.try_send(BrowserEvent::Ended("Another client took over the session.".to_string()));
				extensions.client_left();
				stream.reset();
				return;
			},
			_ = keepalive.tick() => controls.keepalive.touch(),
			command = commands.recv() => match command {
				Some(BrowserCommand::Start) => {
					controls.video.trigger();
					controls.audio_start.trigger();
				},
				Some(BrowserCommand::Input(event)) => {
					let _ = controls.input.handle_raw_input(&event, feedback_tx.clone()).await;
				},
				Some(BrowserCommand::RequestKeyFrame) => controls.video.request_idr_frame(),
				Some(BrowserCommand::InvalidateReferenceFrames { first, last }) => {
					controls.video.invalidate_reference_frames(first, last)
				},
				Some(BrowserCommand::Microphone { sequence, data }) => {
					if let Some(microphone) = &microphone {
						microphone.send(MicrophonePacket { sequence, data });
					}
				},
				Some(BrowserCommand::Stop) => {
					tracing::info!("The browser stopped the session.");
					extensions.client_left();
					stream.reset();
					let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
					return;
				},
				Some(BrowserCommand::Control { kind, body }) => {
					if !stream.handle(kind, &body) {
						extensions.handle(kind, &body);
					}
				},
				None => break,
			},
			Some(feedback) = feedback_rx.recv() => {
				let _ = events.try_send(BrowserEvent::Feedback(feedback.as_packet()));
			},
			copy = copies.recv() => match copy {
				Ok(copy) => {
					if let Some(message) = extensions.copied(&copy) {
						let _ = events.try_send(BrowserEvent::Feedback(message.as_packet()));
					}
				},
				Err(broadcast::error::RecvError::Lagged(_)) => {},
				Err(broadcast::error::RecvError::Closed) => copies = compositor.copies(),
			},
			update = cursor_updates.recv() => match update {
				Ok(update) => {
					// The control stream is reliable: a message sent twice (unreliable and
					// reliable) needs to go once.
					let mut messages = extensions.cursor(&update);
					messages.dedup_by(|a, b| a.body == b.body);
					for message in messages {
						let packet = FeedbackCommand::Extension { kind: message.kind, body: message.body }.as_packet();
						// The look is a state: wait for room rather than lose it.
						let _ = events.send(BrowserEvent::Feedback(packet)).await;
					}
				},
				// Changes were lost: report the whole state again.
				Err(broadcast::error::RecvError::Lagged(_)) => {
					if extensions.cursor_active() {
						compositor.set_cursor_separate(true);
					}
				},
				Err(broadcast::error::RecvError::Closed) => cursor_updates = compositor.cursor_updates(),
			},
			Some(wanted) = microphone_changed(&mut microphone_wanted) => {
				// A state, not a notice: wait for room rather than lose it.
				let _ = events.send(BrowserEvent::Microphone(wanted)).await;
			},
		}
	}

	extensions.client_left();
	stream.reset();

	// The browser went away. Unless another client took over meanwhile, the frames go back to
	// GameStream, where they wait for a Moonlight client, and the session stops after
	// `stream_timeout` without one.
	if attachment.load(Ordering::Relaxed) == generation {
		tracing::info!("The browser detached from the session.");
		controls.audio.set_sink(AudioSink::GameStream);
		controls.video.set_sink(VideoSink::GameStream);
	}
}

/// The next microphone state, or never when the session has no microphone (or the audio clock
/// stopped).
async fn microphone_changed(wanted: &mut Option<watch::Receiver<Option<String>>>) -> Option<Option<String>> {
	if let Some(receiver) = wanted
		&& receiver.changed().await.is_ok()
	{
		return Some(receiver.borrow_and_update().clone());
	}
	std::future::pending().await
}
