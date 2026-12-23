use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

use async_shutdown::ShutdownManager;
use manager::SessionShutdownReason;
use tokio::sync::watch;

use crate::extensions::HdrFormat;
use crate::gpu::GpuContext;
use crate::sandbox::SandboxConfig;
use crate::session::compositor::CompositorConfig;
use crate::session::stream::StartSignal;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioHandle;
use crate::session::stream::audio::AudioPort;
use crate::session::stream::audio::AudioStream;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::audio::SurroundParams;
use crate::session::stream::cipher::SessionCiphers;
use crate::session::stream::client_ids::ClientIds;
use crate::session::stream::control::ControlStream;
use crate::session::stream::control::ControlStreamContext;
use crate::session::stream::control::guests::{GuestLink, GuestLinks};
use crate::session::stream::control::input::pad_sound::PadSoundConfig;
use crate::session::stream::control::{InputHandler, KeepAlive};
use crate::session::stream::video::ClientRole;
use crate::session::stream::video::StatsSender;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::VideoPort;
use crate::session::stream::video::VideoStream;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::VideoStreamHandle;

use self::application::Application;
use self::application::ApplicationConfig;
use self::application::ApplicationContext;
use self::application::scale_envs;
use self::compositor::Compositor;
use self::compositor::CompositorContext;
use self::compositor::LaunchedCompositor;
use self::compositor::frame::HdrModeState;
use self::inhibit::SleepInhibitor;
use self::stream::audio::AudioStreamConfig;
use self::stream::control::ControlStreamConfig;
use self::stream::video::VideoStreamConfig;

pub(crate) mod accessibility;
pub mod application;
pub mod browser;
pub mod compositor;
pub(crate) mod guest_list;
pub mod inhibit;
pub mod manager;
pub(crate) mod quick_suspend;
pub mod stream;

/// Timeout in seconds for the HTTP launch endpoint to wait for the session to launch.
pub(crate) const APP_LAUNCH_HTTP_TIMEOUT_SECS: u64 = 60;

/// Raw session encryption key data.
#[derive(Clone, Debug)]
pub struct SessionKeyData {
	/// AES GCM key used for encoding video / audio / control messages.
	pub remote_input_key: Vec<u8>,

	/// AES GCM initialization vector for video / audio / control messages.
	pub remote_input_key_id: i64,

	/// The session ciphers the client picked in its ANNOUNCE: how the streams use the key.
	pub ciphers: SessionCiphers,

	/// The IDs that tell this client's streams apart on the shared ports.
	pub ids: ClientIds,
}

impl SessionKeyData {
	/// The keys of a client's `/launch` or `/resume`, with new stream IDs.
	pub(crate) fn new(remote_input_key: Vec<u8>, remote_input_key_id: i64) -> Self {
		Self {
			remote_input_key,
			remote_input_key_id,
			// The client's ANNOUNCE sets them.
			ciphers: SessionCiphers::default(),
			ids: ClientIds::generate(),
		}
	}
}

pub(crate) type SessionKeysReceiver = watch::Receiver<SessionKeyData>;
pub(crate) type SessionKeysSender = watch::Sender<SessionKeyData>;

/// Session keys — either raw keys or a watch receiver.
#[derive(Clone, Debug)]
pub enum SessionKeys {
	Keys(SessionKeyData),
	Rx(SessionKeysReceiver),
}

impl SessionKeys {
	pub(crate) fn new(remote_input_key: Vec<u8>, remote_input_key_id: i64) -> Self {
		Self::Keys(SessionKeyData::new(remote_input_key, remote_input_key_id))
	}

	pub(crate) fn clone_rx(&self) -> Option<SessionKeysReceiver> {
		match self {
			Self::Rx(rx) => Some(rx.clone()),
			_ => None,
		}
	}
}

/// Context for a session.
///
/// This is created at launch time and contains all the information about the session
/// that is needed to start the compositor, application, and streams.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SessionContext {
	/// Application to launch.
	pub application: ApplicationConfig,

	/// ID of the application as reported to the client.
	pub application_id: i32,

	/// Resolution of the video stream (width, height).
	pub resolution: (u32, u32),

	/// Refresh rate of the video stream (in Hz), rounded.
	pub refresh_rate: u32,

	/// The exact refresh rate, in thousandths of a hertz (59.94 Hz is 59940).
	pub refresh_rate_millihz: u32,

	/// Encryption keys for encoding traffic.
	pub keys: SessionKeys,

	/// Audio channel count (2, 6, or 8).
	pub audio_channels: AudioChannels,

	/// Audio channel mask.
	pub audio_channel_mask: u32,

	/// Opus multistream layout requested at launch (`surroundParams`).
	/// This stays fixed on resume because the running audio encoder is not rebuilt.
	pub surround_params: Option<SurroundParams>,

	/// If true, the compositor will be launched with HDR support.
	pub hdr: bool,

	/// The protocol extensions the client asked for at launch.
	pub extensions: crate::extensions::LaunchExtensions,
}

/// The state of the session. This enum enforces the session lifecycle:
///
/// 1. `Initialized` — Session created; compositor and app not yet started.
/// 2. `Launched` — Compositor and app are running; waiting for RTSP negotiation.
/// 3. `Active` — Streams are active.
enum SessionState {
	/// Session initialized; compositor and app not yet started.
	Initialized(InitializedSession),
	/// Compositor and app launched; waiting for RTSP PLAY.
	Launched(LaunchedSession),
	/// Streams active.
	Active(Box<ActiveSession>),
}

impl SessionState {
	fn context(&self) -> &SessionContext {
		match self {
			Self::Initialized(session) => session.context(),
			Self::Launched(launched) => launched.context(),
			Self::Active(active) => active.context(),
		}
	}
}

/// Initialized session state — components created, compositor and app not yet started.
pub(crate) struct InitializedSession {
	context: SessionContext,
	/// Names the application's systemd unit and the audio socket directory
	/// (see `SessionManager::new`).
	session_name: String,
	compositor: Compositor,
	audio_stream: AudioStream,
	video_stream: VideoStream,
	control_stream: ControlStream,
	hdr_metadata_rx: watch::Receiver<HdrModeState>,
	stop: ShutdownManager<SessionShutdownReason>,
	sandbox: SandboxConfig,
}

impl InitializedSession {
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn new(
		compositor_config: CompositorConfig,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		address: String,
		context: SessionContext,
		session_name: String,
		gpu: GpuContext,
		stop: ShutdownManager<SessionShutdownReason>,
		stats_tx: StatsSender,
		sandbox: SandboxConfig,
		input_permissions: Arc<AtomicU32>,
	) -> Result<Self, ()> {
		// Create HDR metadata watch channel.
		let (hdr_metadata_tx, hdr_metadata_rx) = watch::channel(HdrModeState::new(context.hdr));

		// Create compositor, audio stream, video stream, and control stream.
		// Read the host's keyboard layout for each stream, so a change on the
		// host applies without a restart.
		let compositor_config = CompositorConfig {
			keyboard: compositor_config.keyboard.resolve().await,
			..compositor_config
		};
		let compositor_context = CompositorContext {
			shared_dir: dirs::runtime_dir().map(|dir| dir.join(&session_name)),
			..CompositorContext::from(&context)
		};
		let (compositor, handles) = Compositor::new(compositor_config, compositor_context, gpu.clone(), stop.clone());
		let pad_microphone = audio_config.microphone;
		let mut audio = AudioStream::new(
			audio_config,
			address.clone(),
			&session_name,
			context.audio_channels,
			context.extensions.headphone_surround,
			stop.clone(),
		)
		.await?;
		audio.night_mode = context.extensions.night_mode;
		audio.play_on_pc = context.extensions.play_on_pc;
		let video_stream = VideoStream::new(
			video_config.clone(),
			address.clone(),
			handles.frames,
			gpu,
			hdr_metadata_tx,
			stop.clone(),
			stats_tx,
		)
		.await?;
		// The pads carry the session's tag, so the udev rule and the sandbox's device task can find
		// them.
		let device_tag = crate::sandbox::device_tag(&session_name);
		// The virtual pad the client picked for its pads, at launch.
		let mut control_config = control_config;
		control_config.gamepad.profile_override = context.extensions.gamepad;
		control_config.gamepad.sound = Some(PadSoundConfig {
			socket: audio.pipewire_socket_path.clone(),
			microphone: pad_microphone,
		});
		let control_stream = ControlStream::new(
			control_config,
			address,
			handles.input,
			device_tag,
			input_permissions,
			stop.clone(),
			context.extensions.controllers.clone(),
		)?;

		Ok(Self {
			context,
			session_name,
			compositor,
			audio_stream: audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
			stop,
			sandbox,
		})
	}

	pub(crate) fn context(&self) -> &SessionContext {
		&self.context
	}

	/// Launch the session — starts the compositor and application, but does not start streams.
	pub(crate) async fn launch(self) -> Result<LaunchedSession, ()> {
		let Self {
			context,
			session_name,
			compositor,
			audio_stream: audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
			stop,
			sandbox,
		} = self;

		let launched_compositor = compositor.launch()?;
		let ready = launched_compositor.ready();
		let pulse_socket_path = audio.pulse_socket_path.clone();
		let pipewire_socket_path = audio.pipewire_socket_path.clone();

		let application = Application::spawn(
			context.application.clone(),
			ApplicationContext {
				pulse_socket_path,
				pipewire_socket_path,
				xdisplay: ready.xdisplay,
				wayland_display: ready.wayland_display.clone(),
				compositor_env: ready.env.clone(),
				// Populate extra_env with width, height and refreshrate values of the client for e.g. scripting
				extra_env: HashMap::from([
					("MOONSHINE_CLIENT_WIDTH".to_string(), context.resolution.0.to_string()),
					("MOONSHINE_CLIENT_HEIGHT".to_string(), context.resolution.1.to_string()),
					(
						"MOONSHINE_CLIENT_FRAMERATE".to_string(),
						context.refresh_rate.to_string(),
					),
				])
				.into_iter()
				.chain(context.extensions.display_scale.into_iter().flat_map(scale_envs))
				.collect(),
				sandbox,
				session_name,
			},
			stop,
		)
		.await?;

		Ok(LaunchedSession {
			context,
			application,
			video_stream,
			launched_compositor,
			audio,
			control_stream,
			hdr_metadata_rx,
		})
	}
}

/// Launched session state — compositor and app running, waiting for RTSP negotiation.
pub(crate) struct LaunchedSession {
	context: SessionContext,
	application: Application,
	video_stream: VideoStream,
	launched_compositor: LaunchedCompositor,
	audio: AudioStream,
	control_stream: ControlStream,
	hdr_metadata_rx: watch::Receiver<HdrModeState>,
}

impl LaunchedSession {
	pub(crate) fn context(&self) -> &SessionContext {
		&self.context
	}

	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn start(
		self,
		video_config: VideoStreamConfig,
		stream_timeout: u64,
		owner_away: u64,
		video_ctx: VideoStreamContext,
		audio_ctx: AudioStreamContext,
		stop: ShutdownManager<SessionShutdownReason>,
		inhibit_sleep: bool,
		usb: Option<Arc<crate::usb::UsbHost>>,
	) -> Result<(ActiveSession, StartSignal, StartSignal), ()> {
		let Self {
			context,
			launched_compositor,
			application,
			audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
		} = self;

		// The compositor reports the *effective* HDR: false when HDR was requested
		// but the GPU fell back to an SDR format.
		let hdr_effective = launched_compositor.hdr();

		// Extract the watch receiver for streams.
		let keys_rx = context.keys.clone_rx().ok_or_else(|| {
			tracing::error!("Session keys not initialized");
		})?;

		let video_format = video_ctx.video_format;
		let capture_timing = video_ctx.capture_timing;
		let audio_layout = audio_ctx.audio_config.stream_config.clone();
		let ten_bit = video_ctx.dynamic_range == crate::session::stream::video::VideoDynamicRange::Hdr;
		let resume = ResumeState::new(video_ctx.clone(), audio_ctx.clone());
		let dvr = video_ctx.dvr.as_ref().and_then(|tap| tap.dvr());

		// Start video stream — gated, returns VideoStreamHandle.
		let (video_handle, video_port) = video_stream
			.start(video_config, video_ctx, keys_rx.clone(), stop.clone())
			.map_err(|()| tracing::error!("Failed to start video stream"))?;

		// Start audio stream — gated, returns its StartSignal.
		let (audio_trigger, audio_handle, audio_port) =
			audio
				.start(audio_ctx, keys_rx, video_handle.audio_repeats())
				.map_err(|()| tracing::error!("Failed to start audio stream"))?;

		// Clone the start flags for external triggering (e.g. bench binary).
		let video_start = video_handle.start_signal();
		let audio_start = audio_trigger.clone();

		// Keep a handle to the video stream so a resuming client can reset its
		// frame counters (see `ActiveSession::reset_video_stream`).
		let video_handle_for_resume = video_handle.clone();

		let mut control_ctx = ControlStreamContext::new(&context, hdr_effective, capture_timing);
		control_ctx.usb = usb;
		control_ctx.sandbox_root = Some(application.suspender().root());
		let controls = SessionControls {
			launch_curtain: control_ctx.launch_curtain.clone(),
			video: video_handle.clone(),
			audio: audio_handle,
			audio_start: audio_trigger.clone(),
			input: control_stream.input_handler(),
			keepalive: KeepAlive::new(),
			kick_gamestream: Arc::new(AtomicBool::new(false)),
			guests: GuestLinks::default(),
			quick_suspend: Arc::new(quick_suspend::QuickSuspend::new(application.suspender())),
		};

		// Start control stream — receives both handles.
		control_stream.start(
			stream_timeout,
			owner_away,
			control_ctx,
			video_handle,
			audio_trigger,
			hdr_metadata_rx,
			controls.keepalive.clone(),
			controls.kick_gamestream.clone(),
			controls.guests.clone(),
			controls.quick_suspend.clone(),
			dvr,
		);

		let sleep_inhibitor = if inhibit_sleep {
			SleepInhibitor::acquire().await
		} else {
			None
		};

		Ok((
			ActiveSession {
				context,
				_application: application,
				video_handle: video_handle_for_resume,
				sleep_inhibitor,
				video_format,
				audio_layout,
				ten_bit,
				resume,
				controls,
				started: std::time::Instant::now(),
				browser: None,
				attachment: Arc::new(AtomicU64::new(0)),
				video_port,
				audio_port,
			},
			video_start,
			audio_start,
		))
	}
}

/// The parts of a running session that a client (Moonlight or a browser) drives.
#[derive(Clone)]
pub(crate) struct SessionControls {
	pub video: VideoStreamHandle,
	pub audio: AudioHandle,
	/// Starts the audio encoder (`StartB`).
	pub audio_start: StartSignal,
	pub input: Arc<InputHandler>,
	pub keepalive: KeepAlive,
	/// Set to end the Moonlight client's stream.
	pub kick_gamestream: Arc<AtomicBool>,
	/// The guests whose streams run beside the owner's.
	pub guests: GuestLinks,
	/// Pauses the game's processes.
	pub quick_suspend: Arc<quick_suspend::QuickSuspend>,
	/// Covers the stream on the client until the app's window is up.
	pub launch_curtain: Arc<crate::session::stream::control::launch_curtain::LaunchCurtain>,
}

#[derive(Debug, PartialEq, Eq)]
enum ResumeAnnounceError {
	NoStagedResume,
	Mismatch(String),
}

#[derive(Default)]
enum PendingResume {
	#[default]
	None,
	Staged(SessionKeyData),
	Announced(SessionKeyData),
}

/// Tracks the running stream parameters and any resuming client's keys held between
/// `/resume`, RTSP ANNOUNCE, and RTSP PLAY.
struct ResumeState {
	video: VideoStreamContext,
	audio: AudioStreamContext,
	pending: PendingResume,
}

impl ResumeState {
	fn new(video: VideoStreamContext, audio: AudioStreamContext) -> Self {
		Self {
			video,
			audio,
			pending: PendingResume::None,
		}
	}

	fn stage(&mut self, keys: SessionKeyData) {
		self.pending = PendingResume::Staged(keys);
	}

	fn clear(&mut self) {
		self.pending = PendingResume::None;
	}

	fn announce(&mut self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Result<(), ResumeAnnounceError> {
		let keys = match mem::take(&mut self.pending) {
			PendingResume::Staged(keys) => keys,
			other => {
				self.pending = other;
				return Err(ResumeAnnounceError::NoStagedResume);
			},
		};
		if let Some(mismatch) = self.mismatch(video, audio) {
			return Err(ResumeAnnounceError::Mismatch(mismatch));
		}
		self.pending = PendingResume::Announced(keys);
		Ok(())
	}

	/// The keys of the client that resumes the session, until PLAY applies them.
	fn pending_keys(&self) -> Option<&SessionKeyData> {
		match &self.pending {
			PendingResume::Staged(keys) | PendingResume::Announced(keys) => Some(keys),
			PendingResume::None => None,
		}
	}

	/// The ciphers that the announced client picked, for its keys.
	fn set_ciphers(&mut self, ciphers: SessionCiphers) {
		if let PendingResume::Announced(keys) = &mut self.pending {
			keys.ciphers = ciphers;
		}
	}

	fn take_announced(&mut self) -> Option<SessionKeyData> {
		match mem::take(&mut self.pending) {
			PendingResume::Announced(keys) => Some(keys),
			other => {
				self.pending = other;
				None
			},
		}
	}

	/// Why a resuming Moonlight client cannot use the running streams, if it cannot. The encoders
	/// and packetizers keep the settings they started with, and another client (or a browser)
	/// may have started them.
	fn mismatch(&self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Option<String> {
		let (running, running_audio) = (&self.video, &self.audio);
		let differences = [
			(running.video_format != video.video_format)
				.then(|| format!("codec {:?} (asked: {:?})", running.video_format, video.video_format)),
			(running.dynamic_range != video.dynamic_range).then(|| {
				format!(
					"dynamic range {:?} (asked: {:?})",
					running.dynamic_range, video.dynamic_range
				)
			}),
			// Dolby Vision and HDR10+ are HDR10 for a client that does not know them.
			(running.hdr_format != video.hdr_format
				&& (running.hdr_format, video.hdr_format) != (HdrFormat::DolbyVision, HdrFormat::Pq))
				.then(|| format!("HDR format {:?} (asked: {:?})", running.hdr_format, video.hdr_format)),
			(running.packed_444 != video.packed_444)
				.then(|| format!("packed 4:4:4 {} (asked: {})", running.packed_444, video.packed_444)),
			(running.chroma_sampling_type != video.chroma_sampling_type).then(|| {
				format!(
					"chroma {:?} (asked: {:?})",
					running.chroma_sampling_type, video.chroma_sampling_type
				)
			}),
			(running.packet_size != video.packet_size)
				.then(|| format!("packet size {} (asked: {})", running.packet_size, video.packet_size)),
			(running.encrypt_video != video.encrypt_video).then(|| {
				format!(
					"video encryption {} (asked: {})",
					running.encrypt_video, video.encrypt_video
				)
			}),
			(running_audio.encrypt_audio != audio.encrypt_audio).then(|| {
				format!(
					"audio encryption {} (asked: {})",
					running_audio.encrypt_audio, audio.encrypt_audio
				)
			}),
			(running_audio.codec != audio.codec)
				.then(|| format!("audio codec {} (asked: {})", running_audio.codec, audio.codec)),
			(running_audio.audio_config.channels != audio.audio_config.channels
				|| running_audio.audio_config.high_quality != audio.audio_config.high_quality)
				.then(|| {
					format!(
						"audio {:?} (high quality {}) (asked: {:?}, high quality {})",
						running_audio.audio_config.channels,
						running_audio.audio_config.high_quality,
						audio.audio_config.channels,
						audio.audio_config.high_quality
					)
				}),
		];
		let differences: Vec<String> = differences.into_iter().flatten().collect();
		(!differences.is_empty()).then(|| differences.join(", "))
	}
}

/// Active session state — streams are active.
pub(crate) struct ActiveSession {
	context: SessionContext,
	_application: Application,
	video_handle: VideoStreamHandle,
	/// Held while the session is active to keep the host awake; dropped on teardown.
	#[allow(dead_code)]
	sleep_inhibitor: Option<SleepInhibitor>,
	/// The codec of the session's encoder. A client must decode it to join.
	video_format: VideoFormat,
	/// The Opus layout of the session's audio. A client must decode it to join.
	audio_layout: crate::session::stream::audio::OpusStreamConfig,
	/// Whether the encoder makes 10-bit HDR video. A client must decode it to join.
	ten_bit: bool,
	resume: ResumeState,
	controls: SessionControls,
	/// When the streams started.
	started: std::time::Instant,
	/// The attached browser, if any.
	browser: Option<browser::Attachment>,
	/// Counts attachments; the client of the current one owns the sinks.
	attachment: Arc<AtomicU64>,
	/// Starts guests' video beside the owner's.
	video_port: VideoPort,
	/// Starts guests' audio beside the owner's.
	audio_port: AudioPort,
}

impl ActiveSession {
	pub(crate) fn context(&self) -> &SessionContext {
		&self.context
	}

	/// End the Moonlight client's stream gracefully; the app keeps running.
	pub(crate) fn end_gamestream_stream(&self) {
		self.controls
			.kick_gamestream
			.store(true, std::sync::atomic::Ordering::Relaxed);
	}

	/// Whether the owner's device is connected to the control stream.
	pub(crate) fn owner_connected(&self) -> bool {
		self.controls.guests.owner_connected()
	}

	/// Whether a guest can join with these streams, and why not. A guest gets its own encoders on
	/// the session's capture and sound, so only what those fix has to match: the dynamic range,
	/// the audio layout and the codec of the sound.
	pub(crate) fn guest_mismatch(&self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Option<String> {
		let (running, running_audio) = (&self.resume.video, &self.resume.audio);
		let differences = [
			(running.dynamic_range != video.dynamic_range).then(|| {
				format!(
					"dynamic range {:?} (asked: {:?})",
					running.dynamic_range, video.dynamic_range
				)
			}),
			(running_audio.codec != audio.codec)
				.then(|| format!("audio codec {} (asked: {})", running_audio.codec, audio.codec)),
			(running_audio.audio_config.channels != audio.audio_config.channels
				|| running_audio.audio_config.high_quality != audio.audio_config.high_quality)
				.then(|| {
					format!(
						"audio {:?} (asked: {:?})",
						running_audio.audio_config.channels, audio.audio_config.channels
					)
				}),
		];
		let differences: Vec<String> = differences.into_iter().flatten().collect();
		(!differences.is_empty()).then(|| differences.join(", "))
	}

	/// Start a guest's encoders and senders beside the owner's. They run until the guest leaves,
	/// `guest_stop` ends them, or the session ends. They start once the guest's control stream
	/// asks to.
	pub(crate) fn start_guest(
		&self,
		device: GuestDevice,
		keys_rx: SessionKeysReceiver,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		session_stop: &ShutdownManager<SessionShutdownReason>,
	) -> Result<(), ()> {
		let GuestDevice {
			id,
			name,
			device_input,
			input: input_permissions,
			media,
			gamepad,
			fingerprint,
			second_screen,
		} = device;
		let guest_stop = ShutdownManager::new();
		// The guest's streams end with the session, and the session finishes stopping only after
		// they did: they hold the session's ports and the GPU.
		let Ok(delay_session) = session_stop.delay_shutdown_token() else {
			return Err(());
		};
		tokio::spawn({
			let session_stop = session_stop.clone();
			let guest_stop = guest_stop.clone();
			async move {
				tokio::select! {
					_ = session_stop.wait_shutdown_triggered() => {
						let _ = guest_stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
					},
					_ = guest_stop.wait_shutdown_triggered() => {},
				}
				guest_stop.wait_shutdown_complete().await;
				drop(delay_session);
			}
		});
		// The guest streams at its own size, an even one, and its encoder scales the capture to
		// it. The capture is expected at the size the owner's stream started with.
		let running = &self.resume.video;
		let mut capture = (running.width, running.height);
		let video = VideoStreamContext {
			width: guest_dimension(video.width),
			height: guest_dimension(video.height),
			..video
		};
		// A second screen streams the compositor's second output, at the stream's own size.
		let own_frames = if second_screen {
			let compositor = self.controls.input.compositor().clone();
			let Some(frames) = compositor.open_second_screen(video.width, video.height) else {
				tracing::warn!("The compositor has no second output for {name}'s second screen.");
				return Err(());
			};
			tracing::info!(
				"{name}'s second screen streams a second output of {}x{}.",
				video.width,
				video.height
			);
			capture = (video.width, video.height);
			let source: crate::session::compositor::CompositorFrames = Default::default();
			let _ = source.set(frames);
			// The output goes with the second screen's streams.
			let ended = guest_stop.clone();
			tokio::spawn(async move {
				ended.wait_shutdown_triggered().await;
				compositor.close_second_screen();
			});
			Some(crate::session::stream::video::frame_hub::FrameHub::new(source))
		} else {
			None
		};
		if !second_screen && (video.width, video.height) != capture {
			tracing::info!(
				"Guest {name} streams at {}x{}, scaled from the capture.",
				video.width,
				video.height
			);
		}
		let input = self
			.controls
			.input
			.guest(
				id,
				guest_stop.clone(),
				Arc::new(AtomicU32::new(input_permissions)),
				(video.width, video.height),
				gamepad,
				second_screen,
			)
			.map_err(|()| tracing::error!("Failed to start a guest's input"))?;
		let video = self
			.video_port
			.start_client(
				video,
				keys_rx.clone(),
				guest_stop.clone(),
				ClientRole::Guest {
					capture,
					frames: own_frames,
				},
			)
			.map_err(|()| tracing::error!("Failed to start a guest's video"))?;
		let audio_start = self
			.audio_port
			.start_guest(&audio, keys_rx.clone(), id, guest_stop.clone())
			.map_err(|()| tracing::error!("Failed to start a guest's audio"))?;
		// A second screen plays no sound and takes no microphone: they stay with the first.
		let microphone = if second_screen {
			None
		} else {
			self.audio_port
				.add_guest_microphone(&audio, keys_rx.clone(), &name, &guest_stop)
		};
		self.controls.guests.add(Arc::new(GuestLink {
			id,
			device_input,
			keys_rx,
			video,
			audio_start,
			stop: guest_stop,
			name,
			input,
			media,
			microphone,
			fingerprint,
			second_screen,
		}));
		Ok(())
	}

	/// Whether microphone `id` reaches the host while another plays.
	pub(crate) fn microphone_busy(&self, id: Option<u64>) -> bool {
		id.is_some_and(|id| self.audio_port.microphone_busy(id))
	}

	/// The session's compositor, for its clipboard.
	pub(crate) fn compositor(&self) -> crate::session::compositor::input::CompositorInput {
		self.controls.input.compositor().clone()
	}

	/// The owner's stream's bitrate, as `/serverinfo` and `/bitrate` show and set it.
	pub(crate) fn http_bitrate(&self) -> crate::session::stream::video::http_bitrate::HttpBitrate {
		self.controls.video.http_bitrate().clone()
	}

	/// The night mode switches of the session's streams.
	pub(crate) fn nights(&self) -> crate::session::stream::audio::NightSwitches {
		self.audio_port.nights()
	}

	/// The game's Quick Suspend.
	pub(crate) fn quick_suspend(&self) -> Arc<quick_suspend::QuickSuspend> {
		self.controls.quick_suspend.clone()
	}

	/// The owner's video.
	pub(crate) fn video(&self) -> VideoStreamHandle {
		self.controls.video.clone()
	}

	/// What is wrong with the owner's stream now, or with a guest's.
	pub(crate) fn problems(&self, guest: Option<&GuestLink>) -> Vec<&'static str> {
		/// The first PING of a stream's audio comes within a second of its start.
		const CONNECTS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
		let input = guest.map_or(&*self.controls.input, |guest| &guest.input);
		// The sound of a browser and of guests goes other ways.
		let silent = guest.is_none()
			&& self.browser.is_none()
			&& self.started.elapsed() > CONNECTS_WITHIN
			&& !self.audio_port.owner_connected();
		[
			(silent, "sound_not_connected"),
			(input.pads_fail(), "controller_driver"),
			(input.input_refused(), "input_not_allowed"),
		]
		.into_iter()
		.filter_map(|(wrong, problem)| wrong.then_some(problem))
		.collect()
	}

	/// The curtain over the start of the app.
	pub(crate) fn launch_curtain(&self) -> Arc<crate::session::stream::control::launch_curtain::LaunchCurtain> {
		self.controls.launch_curtain.clone()
	}

	/// Whether a device joined the game as a guest.
	pub(crate) fn joined_as_guest(&self, fingerprint: &str) -> bool {
		self.controls.guests.joined(fingerprint)
	}

	/// Whether a guest's streams run.
	pub(crate) fn guests_streaming(&self) -> bool {
		self.controls.guests.any()
	}

	/// The guest of a device, while its streams run.
	pub(crate) fn guest_of(&self, fingerprint: &str) -> Option<Arc<GuestLink>> {
		self.controls.guests.by_fingerprint(fingerprint)
	}

	/// The second screen of a device, while its streams run.
	pub(crate) fn second_screen_of(&self, fingerprint: &str) -> Option<Arc<GuestLink>> {
		self.controls.guests.second_screen_of(fingerprint)
	}

	/// The guest numbered `id` in the guest list, while its streams run.
	pub(crate) fn guest(&self, id: u32) -> Option<Arc<GuestLink>> {
		self.controls.guests.by_id(id)
	}

	/// The client that holds the session's pointer: a guest's number, or the owner's (0).
	pub(crate) fn pointer_holder(&self) -> u32 {
		self.controls.input.pointer_holder()
	}

	/// Give the session's pointer to a guest's number, or to the owner's (0).
	pub(crate) fn give_pointer(&self, client: u32) {
		self.controls.input.give_pointer(client);
	}

	/// Arm a video stream reset (frame counters + forced IDR) for a resuming client.
	/// It fires once the client's first video PING arrives.
	pub(crate) fn reset_video_stream(&self) {
		self.video_handle.request_reset();
	}
}

/// The owner's number among the session's microphones: it is the first.
pub(crate) const OWNER_MICROPHONE: u64 = 0;

/// A device that joins the running game beside the owner.
pub(crate) struct GuestDevice {
	/// Its number in the guest list.
	pub id: u32,
	/// Its name, for the log.
	pub name: String,
	/// The inputs its device permissions allow ([`crate::clients::Permissions`] bits).
	pub device_input: u32,
	/// The inputs it may send now: those, as far as its guest permission goes.
	pub input: u32,
	/// What it streams.
	pub media: crate::session::stream::control::guests::GuestMedia,
	/// The virtual pad it picked for its pads.
	pub gamepad: Option<crate::session::stream::control::input::virtual_pad::ProfileKind>,
	/// The certificate fingerprint of its device.
	pub fingerprint: String,
	/// It is the owner's device's second screen: it streams the compositor's second output.
	pub second_screen: bool,
}

/// A guest's width or height as its encoder takes it: even, for 4:2:0, and from 64 to 8192.
/// An encoder that still cannot take the size fails the guest's stream only.
fn guest_dimension(asked: u32) -> u32 {
	(asked & !1).clamp(64, 8192)
}

#[cfg(test)]
mod guest_tests {
	use super::guest_dimension;

	#[test]
	fn a_guest_size_is_even_and_bounded() {
		assert_eq!(guest_dimension(1280), 1280);
		assert_eq!(guest_dimension(1081), 1080);
		assert_eq!(guest_dimension(0), 64);
		assert_eq!(guest_dimension(100_000), 8192);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::AudioConfig;
	use crate::session::stream::video::{VideoChromaSampling, VideoDynamicRange};

	fn keys(id: i64) -> SessionKeyData {
		SessionKeyData::new(vec![0x42; 16], id)
	}

	fn stream_contexts(video_format: VideoFormat) -> (VideoStreamContext, AudioStreamContext) {
		(
			VideoStreamContext {
				width: 1920,
				height: 1080,
				fps: 60,
				packet_size: 1392,
				bitrate: 20_000,
				minimum_fec_packets: 2,
				qos: false,
				video_format,
				dynamic_range: VideoDynamicRange::Sdr,
				chroma_sampling_type: VideoChromaSampling::Yuv420,
				max_reference_frames: 1,
				full_range: false,
				encrypt_video: true,
				fps_millihz: 60_000,
				pyrowave_records: false,
				capture_timing: false,
				fec_gf16: false,
				launch_bitrate_kbps: 20,
				audio_bitrate: None,
				audio_repeat_bps: None,
				counters: Default::default(),
				fec_choice: Default::default(),
				acknowledged_references: false,
				fec_percent: Default::default(),
				away: Default::default(),
				display_luminance: None,
				dvr: None,
				wifi_keep_awake: None,
				timing: Default::default(),
				pace: None,
				jumbo_packets: false,
				hdr_format: Default::default(),
				hdr10_plus: false,
				packed_444: false,
			},
			AudioStreamContext {
				packet_duration_ms: 5,
				qos: false,
				audio_config: AudioConfig::default(),
				encrypt_audio: true,
				microphone_single_framing: false,
				codec: Default::default(),
				redundancy: false,
				dvr: None,
			},
		)
	}

	#[test]
	fn announce_without_staged_resume_returns_no_staged_resume() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let (mismatched_video, mismatched_audio) = stream_contexts(VideoFormat::H264);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		assert_eq!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);

		resume.stage(keys(1));
		resume
			.announce(&video, &audio)
			.map_err(|_| "first announce should succeed")?;
		assert_eq!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);
		assert_eq!(
			resume
				.take_announced()
				.ok_or("announced resume should remain intact")?
				.remote_input_key_id,
			1
		);
		Ok(())
	}

	#[test]
	fn announce_mismatch_clears_staged_resume() {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let (mismatched_video, mismatched_audio) = stream_contexts(VideoFormat::H264);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		assert!(matches!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::Mismatch(msg)) if msg.contains("codec")
		));
		assert!(resume.take_announced().is_none());
		assert_eq!(
			resume.announce(&video, &audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);
	}

	#[test]
	fn resume_requires_announce_before_play() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		assert!(resume.take_announced().is_none());

		resume.announce(&video, &audio).map_err(|_| "announce should succeed")?;
		assert_eq!(
			resume
				.take_announced()
				.ok_or("expected announced keys")?
				.remote_input_key_id,
			1
		);
		assert!(resume.take_announced().is_none());
		Ok(())
	}

	#[test]
	fn new_resume_resets_announced_state_to_staged() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		resume
			.announce(&video, &audio)
			.map_err(|_| "first announce should succeed")?;

		resume.stage(keys(2));
		assert!(resume.take_announced().is_none());
		resume
			.announce(&video, &audio)
			.map_err(|_| "second announce should succeed")?;
		assert_eq!(
			resume
				.take_announced()
				.ok_or("expected replacement keys")?
				.remote_input_key_id,
			2
		);
		Ok(())
	}

	#[test]
	fn clear_discards_staged_and_announced_resume() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		resume.clear();
		assert_eq!(
			resume.announce(&video, &audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);

		resume.stage(keys(2));
		resume.announce(&video, &audio).map_err(|_| "announce should succeed")?;
		resume.clear();
		assert!(resume.take_announced().is_none());
		Ok(())
	}
}
