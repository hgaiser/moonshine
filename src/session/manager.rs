use crate::sandbox::SandboxConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use async_shutdown::ShutdownManager;
use tokio::sync::{Mutex, broadcast, watch};

use crate::ShutdownReason;
use crate::clients::Permissions;
use crate::gpu::GpuContext;
use crate::session::InitializedSession;
use crate::session::ResumeAnnounceError;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionKeys;
use crate::session::SessionKeysSender;
use crate::session::SessionState;
use crate::session::browser::BrowserStream;
use crate::session::compositor::CompositorConfig;
use crate::session::guest_list::{self, Admission, Answer, GuestList, ListError, refusal};
use crate::session::stream::StartSignal;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::audio::{AudioChannels, AudioConfig};
use crate::session::stream::cipher::SessionCiphers;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::control::guests::GuestMedia;
use crate::session::stream::control::input::pointer::OWNER;
use crate::session::stream::control::{GuestJoin, GuestPermission};
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::{StatsSender, StreamEvent, StreamInfo};
use crate::session::stream::video::{VideoChromaSampling, VideoDynamicRange, VideoFormat};

const SESSION_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

/// Where a session is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
	/// Created; the compositor and application are not started yet.
	Initialized,
	/// The compositor and application run; the client has not started the streams yet.
	Launched,
	/// The streams run.
	Active,
}

/// A stream that moved to another device (Continue here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamMove {
	/// The device whose stream ended, if the session knew it.
	pub from: Option<String>,
	/// The device that asked for the stream.
	pub to: String,
	/// When it asked.
	pub since: SystemTime,
}

impl StreamMove {
	/// Whether the move still holds after `client` resumed the session: only the device the
	/// stream moved to completes it. Another device (or the first one again) takes the session
	/// back, and the first device must not be told that its stream went elsewhere.
	fn kept_by(&self, client: Option<&str>) -> bool {
		client == Some(self.to.as_str())
	}
}

/// A snapshot of the current session.
/// A device that joins the running game beside the owner's, between its `/resume` and its PLAY.
struct PendingGuest {
	/// Its number in the guest list.
	id: u32,
	/// The device's name.
	name: String,
	/// What it may do as a guest; `None` streams with the device's own permissions.
	permission: Option<GuestPermission>,
	keys_tx: SessionKeysSender,
	/// What the device asked for in its ANNOUNCE.
	contexts: Option<(VideoStreamContext, AudioStreamContext)>,
	/// A handshake that takes longer than [`GUEST_HANDSHAKE`] is given up.
	since: std::time::Instant,
	/// What the device may do.
	permissions: Permissions,
	/// What it streams.
	media: GuestMedia,
	/// The virtual pad it picked for its pads.
	gamepad: Option<crate::session::stream::control::input::virtual_pad::ProfileKind>,
	/// The certificate fingerprint of the device.
	fingerprint: String,
	/// It is the owner's device's second screen.
	second_screen: bool,
}

/// What a joining device asked for at its `/resume`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GuestChoices {
	/// What it streams.
	pub media: GuestMedia,
	/// The virtual pad for its pads.
	pub gamepad: Option<crate::session::stream::control::input::virtual_pad::ProfileKind>,
	/// It is the owner's device's second screen (`rlSecondScreen=1`).
	pub second_screen: bool,
}

/// How long a joining device has for its RTSP handshake.
pub(crate) const GUEST_HANDSHAKE: std::time::Duration = std::time::Duration::from_secs(20);

impl PendingGuest {
	fn name(&self) -> String {
		self.name.clone()
	}
}

/// What becomes of a device that resumes the running game.
#[derive(Debug)]
pub(crate) enum Join {
	/// It does not join beside the owner: it resumes the game as its owner.
	NotAGuest,
	/// It joins; its RTSP handshake follows.
	Joins,
	/// Another device's handshake runs; it asks again soon.
	Busy,
	/// It waits for the owner's answer; it asks again when the owner lets it in.
	Wait {
		id: u32,
		answer: tokio::sync::oneshot::Receiver<Answer>,
	},
	/// It may not join, and is told this.
	Refused(&'static str),
}

#[derive(Clone, Debug)]
pub struct SessionStatus {
	pub phase: SessionPhase,

	/// The session's application and the parameters the client asked for.
	pub context: SessionContext,

	/// Certificate fingerprint of the client that launched the session, if known.
	pub client: Option<String>,

	/// When the session was initialized.
	pub started: SystemTime,

	/// The video stream as negotiated with the client, once it runs.
	pub stream: Option<StreamInfo>,

	/// Whether a browser can attach to the session again: a browser streamed it and went away.
	pub browser_rejoin: bool,

	/// The last move of the stream to another device, if there was one in this session.
	pub moved: Option<StreamMove>,
}

/// The settings a session is created with. Changes apply to the next session.
#[derive(Clone, Debug)]
pub struct SessionSettings {
	pub compositor: CompositorConfig,
	pub video: VideoStreamConfig,
	pub audio: AudioStreamConfig,
	pub control: ControlStreamConfig,
	/// Time in seconds since last ping after which the stream closes.
	pub stream_timeout: u64,
	/// Whether to inhibit system sleep while a session is active.
	pub inhibit_sleep: bool,
	/// The application sandbox.
	pub sandbox: SandboxConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// Session manager is shutting down.
	ManagerShutdown,
	/// The session was stopped by the user.
	UserStopped,
	/// The launched application exited.
	ApplicationStopped,
	/// Video packet handler stopped unexpectedly.
	VideoPacketHandlerStopped,
	/// Video encoder stopped unexpectedly.
	VideoEncoderStopped,
	/// Audio packet handler stopped unexpectedly.
	AudioPacketHandlerStopped,
	/// The session's PipeWire stopped unexpectedly.
	AudioServerStopped,
	/// Audio encoder stopped unexpectedly.
	AudioEncoderStopped,
	/// Control stream stopped unexpectedly.
	ControlStreamStopped,
	/// Input handler stopped unexpectedly.
	InputHandlerStopped,
	/// Compositor stopped unexpectedly.
	CompositorStopped,
	/// A guest's device left; this ends only the guest's streams.
	GuestLeft,
	/// The owner removed a guest, or its time ended; this ends only the guest's streams.
	GuestRemoved,
}

struct SessionManagerInner {
	/// Configuration for the compositor.
	compositor_config: CompositorConfig,

	/// The Vulkan objects every session shares (see `crate::gpu`).
	gpu: GpuContext,

	/// Names the sessions' systemd unit and audio socket directory.
	session_name: String,

	/// Configuration for the video stream.
	video_config: VideoStreamConfig,

	/// Configuration for the audio stream.
	audio_config: AudioStreamConfig,

	/// Configuration for the control stream.
	control_config: ControlStreamConfig,

	/// Address to bind streams to.
	address: String,

	/// Time in seconds since last ping after which the stream closes.
	stream_timeout: u64,

	/// Whether to inhibit system sleep while a session is active.
	inhibit_sleep: bool,

	/// The application sandbox.
	sandbox: SandboxConfig,

	/// The currently active session, if any.
	session: Option<SessionState>,

	/// Shutdown manager for the active session, used to trigger session shutdown upon request.
	stop: ShutdownManager<SessionShutdownReason>,

	/// Sender for session keys, used to publish updated keys to the running video, audio, and
	/// control streams when RTSP PLAY activates a resume.
	keys_tx: Option<SessionKeysSender>,

	/// Stream contexts received via RTSP ANNOUNCE, consumed by `start_session`.
	video_stream_context: Option<VideoStreamContext>,
	audio_stream_context: Option<AudioStreamContext>,

	/// Broadcast sender for per-frame encoding statistics.
	stats_tx: StatsSender,

	/// Watchdog task for monitoring unexpected session shutdowns.
	stop_watcher: Option<tokio::task::JoinHandle<()>>,

	/// Starts the video pipeline (used by bench / external callers).
	video_start: Option<StartSignal>,

	/// Starts the audio pipeline (used by bench / external callers).
	audio_start: Option<StartSignal>,

	/// Certificate fingerprint of the client that launched the current session, if known.
	session_client: Option<String>,

	/// The last move of the stream to another device in this session (Continue here).
	moved: Option<StreamMove>,

	/// A device that resumed while the owner's device streams, until its RTSP handshake ends.
	pending_guest: Option<PendingGuest>,

	/// The inputs the session's client may send ([`crate::clients::Permissions`] bits). Every
	/// session's input handler shares it, so a resume by another device applies its own.
	input_permissions: Arc<AtomicU32>,

	/// The guests of the running game.
	guest_list: GuestList,

	/// Why each device's stream of the game ended, when the host ended it (it was removed, or
	/// the game ended), for `/serverinfo`; until the device streams again.
	last_failures: HashMap<String, &'static str>,

	/// When the current session was initialized.
	session_started: Option<SystemTime>,

	/// Shutdown manager for the entire application.
	shutdown: ShutdownManager<ShutdownReason>,

	/// Trigger token for the session manager's own shutdown trigger.
	///
	/// Used to trigger an application shutdown if the session manager stops unexpectedly.
	_trigger_token: async_shutdown::TriggerShutdownToken<ShutdownReason>,

	/// Delay token for the session manager's own shutdown trigger.
	///
	/// Used to delay shutdown until the session manager has cleaned up.
	_delay_token: async_shutdown::DelayShutdownToken<ShutdownReason>,
	/// The DVR, which takes the owner's streams.
	dvr: Option<Arc<crate::dvr::Dvr>>,
	/// USB forwarding, for the owner.
	usb: Option<Arc<crate::usb::UsbHost>>,
}

impl SessionManagerInner {
	/// The joining guest, while its handshake has time left.
	fn pending_guest(&mut self) -> Option<&PendingGuest> {
		if self
			.pending_guest
			.as_ref()
			.is_some_and(|guest| guest.since.elapsed() >= GUEST_HANDSHAKE)
		{
			tracing::info!("A joining guest's handshake took too long.");
			self.pending_guest = None;
		}
		self.pending_guest.as_ref()
	}

	/// Forget the session. Returns the session itself: dropping it stops the application, which
	/// can take as long as the sandbox's stop timeout, so drop it after the lock is released.
	#[must_use = "dropping the session can block; drop it after releasing the lock"]
	fn reset_session(&mut self) -> Option<SessionState> {
		if let Some(handle) = self.stop_watcher.take() {
			handle.abort();
		}
		if let Some(dvr) = &self.dvr {
			dvr.untap();
		}
		let session = self.session.take();
		self.keys_tx = None;
		self.video_stream_context = None;
		self.audio_stream_context = None;
		self.video_start = None;
		self.audio_start = None;
		self.session_client = None;
		self.moved = None;
		self.pending_guest = None;
		// What devices were told about this game is old news now; its guests learn it ended.
		self.last_failures.clear();
		for fingerprint in self.guest_list.end_game() {
			self.last_failures.insert(fingerprint, refusal::GAME_OVER);
		}
		self.session_started = None;
		self.stop = ShutdownManager::new();
		session
	}

	/// End guest `id`'s streams, if they run, and tell its device `why`.
	fn end_guest(&mut self, id: u32, fingerprint: String, why: &'static str) {
		if let Some(SessionState::Active(active)) = self.session.as_ref()
			&& let Some(link) = active.guest(id)
		{
			tracing::info!("Guest {} leaves the game: {why}.", link.name);
			link.end(SessionShutdownReason::GuestRemoved);
		}
		if self.pending_guest.as_ref().is_some_and(|guest| guest.id == id) {
			self.pending_guest = None;
		}
		self.last_failures.insert(fingerprint, why);
	}

	/// End the places of the guests whose time ended.
	fn expire_guests(&mut self) {
		for place in self.guest_list.expire(SystemTime::now()) {
			self.end_guest(place.id, place.fingerprint, refusal::EXPIRED);
		}
	}
}

impl Drop for SessionManagerInner {
	fn drop(&mut self) {
		if let Some(handle) = self.stop_watcher.take() {
			handle.abort();
		}
		if self.session.is_some() {
			tracing::debug!("Stopping active session before shutdown.");
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
			// Wait until shutdown completed.
			if let Ok(handle) = tokio::runtime::Handle::try_current() {
				handle.block_on(self.stop.wait_shutdown_complete());
			}
		}
	}
}

#[derive(Clone)]
pub struct SessionManager {
	inner: Arc<Mutex<SessionManagerInner>>,
	stats_tx: StatsSender,
}

impl SessionManager {
	/// `session_name` names the application's transient systemd unit
	/// (`<session_name>-session.service`) and the folder of the session's PipeWire
	/// (`$XDG_RUNTIME_DIR/<session_name>`). The server uses `"moonshine"`.
	/// Another session manager in the same user session, such as
	/// `moonshine-bench`, needs a name of its own: starting a session stops a
	/// leftover unit of the same name and replaces the socket, which would end
	/// the server's session.
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		compositor_config: CompositorConfig,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		address: String,
		stream_timeout: u64,
		inhibit_sleep: bool,
		sandbox: SandboxConfig,
		session_name: &str,
		gpu: GpuContext,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let trigger_token = shutdown.trigger_shutdown_token(ShutdownReason::SessionManagerShutdown);
		let delay_token = shutdown.delay_shutdown_token().map_err(|e| {
			tracing::error!("Failed to create delay shutdown token: {e:?}");
		})?;

		let inner = SessionManagerInner {
			compositor_config,
			gpu,
			session_name: session_name.to_string(),
			video_config,
			audio_config,
			control_config,
			address,
			stream_timeout,
			inhibit_sleep,
			sandbox,
			session: None,
			stop: ShutdownManager::new(),
			keys_tx: None,
			video_stream_context: None,
			audio_stream_context: None,
			stats_tx: StatsSender::new(256),
			stop_watcher: None,
			video_start: None,
			audio_start: None,
			session_client: None,
			moved: None,
			pending_guest: None,
			input_permissions: Arc::new(AtomicU32::new(Permissions::SESSION)),
			guest_list: GuestList::default(),
			last_failures: HashMap::new(),
			session_started: None,
			dvr: None,
			usb: None,
			shutdown: shutdown.clone(),
			_trigger_token: trigger_token,
			_delay_token: delay_token,
		};

		let stats_tx = inner.stats_tx.clone();
		let inner = Arc::new(Mutex::new(inner));

		Ok(Self { inner, stats_tx })
	}

	/// Returns a receiver for video statistics: each stream's start with its parameters, every
	/// frame's timings, and the stream's end.
	///
	/// Call **before** `initialize_session()` to receive stats from the start.
	/// Multiple receivers can be created — each receives a copy of every message.
	pub fn bench_stats_receiver(&self) -> tokio::sync::broadcast::Receiver<StreamEvent> {
		self.stats_tx.subscribe()
	}

	/// Returns the video stream in progress, if any, and a receiver for every event after it.
	///
	/// Joining partway through a stream, the stream's start comes from the first and everything
	/// after it from the second, with nothing missed or repeated.
	pub fn join_stats(&self) -> (Option<StreamInfo>, broadcast::Receiver<StreamEvent>) {
		self.stats_tx.join()
	}

	/// Trigger the video and audio pipelines to start encoding.
	///
	/// In the normal flow, this is triggered by the control stream when the
	/// client sends `StartB`. Call this from external callers (e.g. bench binary)
	/// that have no Moonlight client. Must be called after `start_session()`.
	pub async fn trigger_streams_start(&self) {
		let inner = self.inner.lock().await;
		for start in [&inner.video_start, &inner.audio_start].into_iter().flatten() {
			start.trigger();
		}
	}

	/// Set the video and audio stream contexts after receiving RTSP ANNOUNCE.
	pub async fn set_stream_context(
		&self,
		video_stream_context: VideoStreamContext,
		audio_stream_context: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), ()> {
		let mut inner = self.inner.lock().await;
		let guard = &mut *inner;
		// The streams read the ciphers with the keys.
		let set_ciphers = |guard: &SessionManagerInner| {
			if let Some(keys_tx) = &guard.keys_tx {
				keys_tx.send_if_modified(|keys| std::mem::replace(&mut keys.ciphers, ciphers) != ciphers);
			}
		};
		match guard.session.as_mut() {
			Some(SessionState::Launched(launched)) => {
				tracing::debug!("Stream contexts received via RTSP ANNOUNCE.");
				let (mut video_stream_context, mut audio_stream_context) = (video_stream_context, audio_stream_context);
				// The DVR takes the owner's stream.
				// A player cannot show the samples of a packed 4:4:4 stream.
				let packed_444 = video_stream_context.packed_444;
				if packed_444 && guard.dvr.is_some() {
					tracing::debug!("Stream DVR does not record this stream: it is packed 4:4:4.");
				}
				if let Some(dvr) = guard.dvr.as_ref().filter(|_| !packed_444) {
					let tap = dvr.tap(crate::dvr::facts(
						&video_stream_context,
						&launched.context().application.title,
					));
					if let Some(tap) = &tap
						&& matches!(
							audio_stream_context.codec,
							crate::session::stream::audio::AudioCodec::Opus
						) {
						let config = &audio_stream_context.audio_config.stream_config;
						let channels = config.channels as u8;
						tap.set_audio(
							crate::dvr::mp4::OpusLayout {
								channels,
								streams: config.streams,
								coupled_streams: config.coupled_streams,
								mapping: config.mapping[..usize::from(channels)].to_vec(),
							},
							audio_stream_context.packet_duration_ms * 48,
						);
					}
					video_stream_context.dvr = tap.clone();
					audio_stream_context.dvr = tap;
				}
				guard.video_stream_context = Some(video_stream_context);
				guard.audio_stream_context = Some(audio_stream_context);
				set_ciphers(guard);
				Ok(())
			},
			Some(SessionState::Initialized(_)) => {
				tracing::warn!("SetStreamContext rejected: session not yet launched (Initialized state)");
				Err(())
			},
			Some(SessionState::Active(active))
				if guard
					.pending_guest
					.as_ref()
					.is_some_and(|guest| guest.since.elapsed() < GUEST_HANDSHAKE) =>
			{
				if let Some(mismatch) = active.guest_mismatch(&video_stream_context, &audio_stream_context) {
					tracing::warn!(
						"A guest cannot join: the running stream differs from what it asks for: {mismatch}."
					);
					guard.pending_guest = None;
					return Err(());
				}
				let guest = guard.pending_guest.as_mut().expect("checked above");
				guest.keys_tx.send_modify(|keys| keys.ciphers = ciphers);
				guest.contexts = Some((video_stream_context, audio_stream_context));
				tracing::debug!("Stream contexts of guest {} received via RTSP ANNOUNCE.", guest.name());
				Ok(())
			},
			Some(SessionState::Active(active)) => {
				// Client is resuming an already-running session (reconnect). The video,
				// audio, and control streams keep running and re-learn the client's
				// address from its PINGs. PLAY applies the keys received via `/resume`,
				// so accept the re-ANNOUNCE without storing new contexts unless the
				// client asks for a stream that differs from the running one.
				match active.resume.announce(&video_stream_context, &audio_stream_context) {
					Ok(()) => {
						tracing::info!("Resuming active session: accepting RTSP ANNOUNCE from reconnecting client.");
						// PLAY applies them with the keys.
						active.resume.set_ciphers(ciphers);
						Ok(())
					},
					Err(ResumeAnnounceError::NoStagedResume) => {
						tracing::warn!("SetStreamContext rejected: no staged resume for active session");
						Err(())
					},
					Err(ResumeAnnounceError::Mismatch(mismatch)) => {
						tracing::warn!(
							"A client cannot resume the session: the running stream differs from what it asks for: {mismatch}. Stop the session first."
						);
						Err(())
					},
				}
			},
			None => {
				tracing::warn!("SetStreamContext rejected: no active session");
				Err(())
			},
		}
	}

	/// A snapshot of the current session, if there is one.
	pub async fn status(&self) -> Option<SessionStatus> {
		let guard = self.inner.lock().await;
		let session = guard.session.as_ref()?;
		let phase = match session {
			SessionState::Initialized(_) => SessionPhase::Initialized,
			SessionState::Launched(_) => SessionPhase::Launched,
			SessionState::Active(_) => SessionPhase::Active,
		};
		Some(SessionStatus {
			phase,
			context: session.context().clone(),
			client: guard.session_client.clone(),
			started: guard.session_started.unwrap_or_else(SystemTime::now),
			stream: self.stats_tx.join().0,
			browser_rejoin: matches!(session, SessionState::Active(active) if active.browser_can_rejoin()),
			moved: guard.moved.clone(),
		})
	}

	/// The resume of `fingerprint` was refused: if the stream was moving to it, the move failed,
	/// and the device that had the session has it again.
	pub(crate) async fn resume_refused(&self, fingerprint: Option<&str>) {
		let mut guard = self.inner.lock().await;
		if guard.moved.as_ref().is_some_and(|moved| moved.kept_by(fingerprint)) {
			tracing::info!("The device that continues here could not resume; the move is dropped.");
			guard.moved = None;
		}
	}

	/// Continue here: the stream of the session's device ends, the app keeps running, and the
	/// session notes that the stream moved to `to`, which resumes it next. `None` when there is no
	/// session; the session's status otherwise.
	pub(crate) async fn continue_here(&self, to: &str) -> Option<SessionStatus> {
		{
			let mut guard = self.inner.lock().await;
			let session = guard.session.as_ref()?;
			if guard.session_client.as_deref() != Some(to) {
				tracing::info!("Another device continues the session here; ending the current device's stream.");
				if let SessionState::Active(active) = session {
					active.end_gamestream_stream();
				}
				guard.moved = Some(StreamMove {
					from: guard.session_client.clone(),
					to: to.to_string(),
					since: SystemTime::now(),
				});
			}
		}
		self.status().await
	}

	/// End the stream of the device that plays; the game runs on, and the device may resume it.
	pub(crate) async fn end_client_stream(&self) {
		let guard = self.inner.lock().await;
		if let Some(SessionState::Active(active)) = guard.session.as_ref() {
			active.end_gamestream_stream();
		}
	}

	/// Record which client launched the current session.
	/// The device that streams the session now, and what it may do.
	pub(crate) async fn set_session_client(&self, fingerprint: Option<String>, permissions: Permissions) {
		let mut guard = self.inner.lock().await;
		if guard.session.is_some() {
			if guard
				.moved
				.as_ref()
				.is_some_and(|moved| !moved.kept_by(fingerprint.as_deref()))
			{
				guard.moved = None;
			}
			if let Some(fingerprint) = &fingerprint {
				guard.last_failures.remove(fingerprint);
			}
			guard.session_client = fingerprint;
			guard
				.input_permissions
				.store(permissions.0 & Permissions::STREAM, Ordering::Relaxed);
		}
	}

	/// Replace the settings that sessions are created with. A running session keeps its settings.
	pub async fn update_settings(&self, settings: SessionSettings) {
		let mut guard = self.inner.lock().await;
		guard.compositor_config = settings.compositor;
		guard.video_config = settings.video;
		guard.audio_config = settings.audio;
		guard.control_config = settings.control;
		guard.stream_timeout = settings.stream_timeout;
		guard.inhibit_sleep = settings.inhibit_sleep;
		guard.sandbox = settings.sandbox;
	}

	/// Get the current session context if there is an active session; otherwise return `None`.
	pub async fn get_session_context(&self) -> Result<Option<SessionContext>, ()> {
		let guard = self.inner.lock().await;
		Ok(guard.session.as_ref().map(|s| s.context().clone()))
	}

	/// Initialize a new session with the provided context.
	///
	/// The session is not launched until `launch_session` is called.
	pub async fn initialize_session(&self, mut context: SessionContext) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;

		if guard.session.is_some() || guard.keys_tx.is_some() {
			tracing::warn!("Session already initialized, rejecting InitializeSession command.");
			return Err(());
		}

		// Extract the raw keys from context and create the watch channel.
		let session_keys = match context.keys {
			SessionKeys::Keys(data) => data,
			SessionKeys::Rx(_) => {
				tracing::error!("Session keys already initialized as a watch receiver");
				return Err(());
			},
		};
		let (tx, rx) = watch::channel(session_keys);
		context.keys = SessionKeys::Rx(rx);

		let compositor_config = guard.compositor_config.clone();
		let gpu = guard.gpu.clone();
		let session_name = guard.session_name.clone();
		let video_config = guard.video_config.clone();
		let audio_config = guard.audio_config.clone();
		let control_config = guard.control_config.clone();
		let address = guard.address.clone();
		let stop = guard.stop.clone();
		let stats_tx = guard.stats_tx.clone();
		let sandbox = guard.sandbox.clone();
		// Until a device is known (the browser, or a launch without a certificate), any input.
		guard.input_permissions.store(Permissions::SESSION, Ordering::Relaxed);
		let input_permissions = guard.input_permissions.clone();
		let session = InitializedSession::new(
			compositor_config,
			video_config,
			audio_config,
			control_config,
			address,
			context,
			session_name,
			gpu,
			stop,
			stats_tx,
			sandbox,
			input_permissions,
		)
		.await;
		let Ok(session) = session else {
			// The parts that did start stop, and may have triggered this session's stop: the next
			// session needs a new one.
			let _ = guard.stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
			guard.stop = ShutdownManager::new();
			return Err(());
		};
		guard.session = Some(SessionState::Initialized(session));
		guard.session_started = Some(SystemTime::now());

		spawn_session_watchdog(&self.inner, &mut guard);
		tracing::info!("Session initialized successfully, waiting to be launched.");

		// Set the keys sender here so that it is not set if session initialization failed.
		guard.keys_tx = Some(tx);
		Ok(())
	}

	/// Launch the session by starting the compositor and application, but don't start streams until RTSP ANNOUNCE is received.
	pub async fn launch_session(&self) -> Result<(), ()> {
		let session = {
			let mut guard = self.inner.lock().await;
			match guard.session.take() {
				Some(SessionState::Initialized(session)) => session,
				Some(SessionState::Launched(launched)) => {
					guard.session = Some(SessionState::Launched(launched));
					tracing::warn!("LaunchSession rejected: session already launched");
					return Err(());
				},
				Some(SessionState::Active(active)) => {
					guard.session = Some(SessionState::Active(active));
					tracing::warn!("LaunchSession rejected: session already active");
					return Err(());
				},
				None => {
					tracing::warn!("LaunchSession rejected: no active session");
					return Err(());
				},
			}
		};

		tracing::info!("Launching session (starting compositor and app).");
		match session.launch().await {
			Ok(launched) => {
				let mut guard = self.inner.lock().await;
				guard.session = Some(SessionState::Launched(launched));
				tracing::info!("Session launched successfully, waiting for RTSP ANNOUNCE.");
				Ok(())
			},
			Err(()) => {
				let mut guard = self.inner.lock().await;
				let session = guard.reset_session();
				drop(guard);
				drop(session);
				tracing::warn!("Failed to launch session, waiting for new session.");
				Err(())
			},
		}
	}

	/// Start the video and audio streams.
	///
	/// Returns `Ok(())` only after all three streams (video, audio, control) are
	/// successfully constructed. Returns `Err(())` if any stream fails to initialize.
	pub async fn start_session(&self) -> Result<(), ()> {
		let (launched, video_stream_context, audio_stream_context, stop) = {
			let mut guard = self.inner.lock().await;
			let video_stream_context = guard.video_stream_context.take();
			let audio_stream_context = guard.audio_stream_context.take();
			match guard.session.take() {
				Some(SessionState::Launched(launched)) => {
					(launched, video_stream_context, audio_stream_context, guard.stop.clone())
				},
				Some(SessionState::Initialized(session)) => {
					guard.session = Some(SessionState::Initialized(session));
					guard.session_started = Some(SystemTime::now());
					tracing::warn!("StartSession rejected: session not yet launched");
					return Err(());
				},
				Some(SessionState::Active(active)) if guard.pending_guest.is_some() => {
					let guest = guard.pending_guest.take().expect("checked above");
					let name = guest.name();
					let result = match guest.contexts {
						Some((video, audio)) if guest.since.elapsed() < GUEST_HANDSHAKE => {
							let stop = guard.stop.clone();
							// The device's input, as far as its guest permission goes.
							// A microphone alone sends no input.
							let device_input = match guest.media {
								GuestMedia::MicOnly => 0,
								_ => guest.permissions.0 & Permissions::SESSION,
							};
							let input = match guest.permission {
								Some(permission) => {
									tracing::info!("Guest {name} joins with the {permission:?} permission.");
									device_input & permission.input()
								},
								None => {
									tracing::info!("Device {name} streams beside the owner with its own permissions.");
									device_input
								},
							};
							// A paused game shows a guest nothing, and a guest keeps it from pausing.
							active.quick_suspend().resume(&format!("Guest {name}'s arrival"));
							let device = crate::session::GuestDevice {
								id: guest.id,
								name,
								device_input,
								input,
								media: guest.media,
								gamepad: guest.gamepad,
								fingerprint: guest.fingerprint.clone(),
								second_screen: guest.second_screen,
							};
							active.start_guest(device, guest.keys_tx.subscribe(), video, audio, &stop)
						},
						_ => {
							tracing::warn!("Guest {name} sent PLAY without a timely ANNOUNCE.");
							Err(())
						},
					};
					guard.session = Some(SessionState::Active(active));
					return result;
				},
				Some(SessionState::Active(mut active)) => {
					let result = if let Some(keys_tx) = guard.keys_tx.as_ref() {
						if let Some(keys) = active.resume.take_announced() {
							keys_tx.send_replace(keys);
							// A Moonlight client takes the session over from a browser.
							active.attach_gamestream();
							// The reconnecting client is a fresh Moonlight session that expects
							// frame numbers to start at 1, so reset the video frame counters and
							// force an IDR; otherwise it sees the running counter as a huge frame
							// gap and reports a poor connection. The reset fires on the client's
							// first video PING, once its new address is known.
							active.reset_video_stream();
							tracing::info!(
								"Resuming active session: applying resume keys and resetting video frame counter."
							);
							Ok(())
						} else {
							tracing::warn!("StartSession rejected: no announced resume for active session");
							Err(())
						}
					} else {
						tracing::warn!("Active streaming session has no key sender; rejecting PLAY.");
						Err(())
					};
					guard.session = Some(SessionState::Active(active));
					return result;
				},
				None => {
					tracing::warn!("StartSession rejected: no active session");
					return Err(());
				},
			}
		};

		let video_stream_context = video_stream_context.ok_or_else(|| {
			tracing::error!("VideoStreamContext not set");
		})?;
		let audio_stream_context = audio_stream_context.ok_or_else(|| {
			tracing::error!("AudioStreamContext not set");
		})?;

		tracing::info!("Starting session streams.");
		let mut guard = self.inner.lock().await;
		let video_config = guard.video_config.clone();
		let stream_timeout = guard.stream_timeout;
		let owner_away = guard.control_config.owner_away;
		match launched
			.start(
				video_config,
				stream_timeout,
				owner_away,
				video_stream_context,
				audio_stream_context,
				stop,
				guard.inhibit_sleep,
				guard.usb.clone(),
			)
			.await
		{
			Ok((active, video_start, audio_start)) => {
				guard.session = Some(SessionState::Active(Box::new(active)));
				guard.video_start = Some(video_start);
				guard.audio_start = Some(audio_start);
				Ok(())
			},
			Err(()) => {
				let session = guard.reset_session();
				drop(guard);
				drop(session);
				tracing::error!("Failed to start session streams.");
				Err(())
			},
		}
	}

	/// Stop the session and return to Uninitialized state.
	/// A guest's quit: the guest of device `caller` leaves, and the game, which another device
	/// started, runs on. `false` when the caller did not join the game as a guest.
	pub(crate) async fn leave_as_guest(&self, caller: &str) -> bool {
		let guard = self.inner.lock().await;
		if guard.session_client.as_deref() == Some(caller) {
			return false;
		}
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return false;
		};
		if !active.joined_as_guest(caller) {
			return false;
		}
		match active.guest_of(caller) {
			Some(guest) => {
				tracing::info!("Guest {} quits; the game runs on for its owner.", guest.name);
				guest.end(SessionShutdownReason::GuestLeft);
			},
			None => tracing::info!("A guest that left asks to quit; the game runs on for its owner."),
		}
		true
	}

	/// The bitrate of the second screen of the device of `caller`, while it streams.
	pub(crate) async fn second_screen_bitrate(
		&self,
		caller: &str,
	) -> Option<crate::session::stream::video::http_bitrate::HttpBitrate> {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return None;
		};
		active
			.second_screen_of(caller)
			.map(|link| link.video.http_bitrate().clone())
	}

	/// The device of `caller` quits its second screen: its streams end, and the game runs on.
	/// Whether it had one.
	pub(crate) async fn leave_second_screen(&self, caller: &str) -> bool {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return false;
		};
		match active.second_screen_of(caller) {
			Some(link) => {
				tracing::info!("{}'s second screen closes; the game runs on.", link.name);
				link.end(SessionShutdownReason::GuestLeft);
				true
			},
			None => false,
		}
	}

	pub async fn stop_session(&self) -> Result<(), ()> {
		let (stop, shutdown, session) = {
			let mut guard = self.inner.lock().await;
			match guard.session {
				Some(_) => {},
				None => return Ok(()),
			}
			let stop = guard.stop.clone();
			let shutdown = guard.shutdown.clone();

			let session = guard.reset_session();
			(stop, shutdown, session)
		};
		// Drop the session first, which drops the Application. This can take as long as the
		// sandbox's stop timeout, so do it without the lock.
		drop(session);

		// Then trigger shutdown of the compositor & streams.
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);

		wait_for_session_shutdown(&stop, &shutdown, SESSION_SHUTDOWN_TIMEOUT_SECS).await?;
		tracing::info!("Session stopped by user, waiting for new session.");
		Ok(())
	}

	/// Stream to a browser: start a new session, or attach again to the session of a browser that
	/// went away. Any other session has to stop first.
	pub async fn stream_to_browser(&self, request: BrowserStreamRequest) -> Result<BrowserStream, String> {
		let joining = {
			let guard = self.inner.lock().await;
			match &guard.session {
				None => false,
				Some(SessionState::Active(active)) if active.browser_can_rejoin() => true,
				Some(SessionState::Active(_)) => {
					return Err("Another device streams now. Stop that stream first.".to_string());
				},
				Some(_) => return Err("A client is starting a session. Try again in a moment.".to_string()),
			}
		};

		if !joining {
			self.start_browser_session(&request).await?;
		}

		let mut guard = self.inner.lock().await;
		let stop = guard.stop.clone();
		match guard.session.as_mut() {
			Some(SessionState::Active(active)) => {
				active.attach_browser(&request.codecs, &request.codecs_10bit, request.bitrate, stop)
			},
			_ => Err("The session stopped before the browser could attach.".to_string()),
		}
	}

	/// Start a session for a browser, through all of a Moonlight client's steps.
	async fn start_browser_session(&self, request: &BrowserStreamRequest) -> Result<(), String> {
		let failed = "The session failed to start. The log of Moonshine says why.".to_string();
		let codecs = if request.hdr {
			&request.codecs_10bit
		} else {
			&request.codecs
		};
		let video_format = *codecs
			.first()
			.ok_or_else(|| "The browser can decode none of the codecs of this computer.".to_string())?;

		// The browser's connection is encrypted already, so these keys only fill the context.
		let mut key = vec![0u8; 16];
		let mut key_id = [0u8; 8];
		rsa::rand_core::RngCore::fill_bytes(&mut rsa::rand_core::OsRng, &mut key);
		rsa::rand_core::RngCore::fill_bytes(&mut rsa::rand_core::OsRng, &mut key_id);

		self.initialize_session(SessionContext {
			application: request.application.clone(),
			application_id: request.application_id,
			resolution: (request.width, request.height),
			refresh_rate: request.fps,
			refresh_rate_millihz: request.fps * 1000,
			keys: SessionKeys::new(key, i64::from_le_bytes(key_id) & 0x7fff_ffff),
			audio_channels: request.audio_channels,
			audio_channel_mask: channel_mask(request.audio_channels),
			surround_params: None,
			hdr: request.hdr,
			extensions: Default::default(),
		})
		.await
		.map_err(|()| failed.clone())?;

		let launched = tokio::time::timeout(
			std::time::Duration::from_secs(crate::session::APP_LAUNCH_HTTP_TIMEOUT_SECS),
			self.launch_session(),
		)
		.await;
		if !matches!(launched, Ok(Ok(()))) {
			let _ = self.stop_session().await;
			return Err("The application failed to start. The log of Moonshine says why.".to_string());
		}

		let video = VideoStreamContext {
			width: request.width,
			height: request.height,
			fps: request.fps,
			fps_millihz: request.fps * 1000,
			// Moonlight's default, for a Moonlight client that takes the session over.
			packet_size: 1392,
			bitrate: request.bitrate,
			minimum_fec_packets: 2,
			qos: false,
			video_format,
			dynamic_range: if request.hdr {
				VideoDynamicRange::Hdr
			} else {
				VideoDynamicRange::Sdr
			},
			// A browser plays HDR as PQ.
			hdr_format: Default::default(),
			hdr10_plus: false,
			packed_444: false,
			// The browser frames PyroWave itself.
			pyrowave_records: false,
			capture_timing: false,
			fec_gf16: false,
			wifi_keep_awake: None,
			chroma_sampling_type: if request.yuv444 && video_format == VideoFormat::PyroWave {
				VideoChromaSampling::Yuv444
			} else {
				VideoChromaSampling::Yuv420
			},
			// The browser recovers from a lost frame with reference frame invalidation. It sees a
			// loss later than Moonlight does (it waits for late datagrams), so it gets the most.
			max_reference_frames: crate::rtsp::MAX_REFERENCES,
			full_range: false,
			encrypt_video: false,
			launch_bitrate_kbps: (request.bitrate / 1000) as u32,
			audio_bitrate: None,
			audio_repeat_bps: None,
			counters: Default::default(),
			timing: Default::default(),
			pace: None,
			jumbo_packets: false,
			fec_choice: Default::default(),
			acknowledged_references: false,
			fec_percent: Default::default(),
			away: Default::default(),
			// A browser sends no calibration.
			display_luminance: None,
			dvr: None,
		};
		let audio = AudioStreamContext {
			microphone_single_framing: false,
			packet_duration_ms: 10,
			qos: false,
			// High-quality surround packets do not fit in one datagram on every path (Tailscale's
			// MTU is 1280), so surround uses the normal quality.
			audio_config: AudioConfig::from_channels(
				request.audio_channels,
				channel_mask(request.audio_channels),
				request.audio_channels == AudioChannels::Stereo,
			),
			// A browser gets plain Opus either way; a Moonlight client that takes over asks for
			// encrypted audio (Moonlight does on a LAN), and the running encoder must match.
			encrypt_audio: true,
			codec: Default::default(),
			redundancy: false,
			dvr: None,
		};
		// A browser gets plain media; a Moonlight client that takes over sends its own ciphers.
		if self
			.set_stream_context(video, audio, SessionCiphers::default())
			.await
			.is_err()
			|| self.start_session().await.is_err()
		{
			let _ = self.stop_session().await;
			return Err(failed);
		}
		Ok(())
	}

	/// The stream IDs of the client whose RTSP handshake runs: a joining guest's, or else those of
	/// the client that launched or resumed the session last, also of one that resumes it now.
	pub(crate) async fn client_ids(&self) -> Option<crate::session::stream::client_ids::ClientIds> {
		let mut guard = self.inner.lock().await;
		if let Some(guest) = guard.pending_guest() {
			return Some(guest.keys_tx.borrow().ids);
		}
		if let Some(SessionState::Active(active)) = guard.session.as_ref()
			&& let Some(keys) = active.resume.pending_keys()
		{
			return Some(keys.ids);
		}
		guard.keys_tx.as_ref().map(|keys| keys.borrow().ids)
	}

	/// A device resumes the running game. It joins it when it is another device than the owner's,
	/// and not the one the stream moved to: it then streams beside the owner, with `keys`, as
	/// `guest_join` says. With `off`, it joins only while the owner's device streams, and takes the
	/// game over otherwise. `name` is the device's name.
	pub(crate) async fn join_as_guest(
		&self,
		fingerprint: Option<&str>,
		name: &str,
		permissions: Permissions,
		keys: &SessionKeyData,
		choices: GuestChoices,
	) -> Join {
		let GuestChoices {
			media,
			gamepad,
			second_screen,
		} = choices;
		let mut guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return Join::NotAGuest;
		};
		let owner = guard.session_client.as_deref();
		let moved_here = guard.moved.as_ref().is_some_and(|moved| moved.kept_by(fingerprint));
		let Some(fingerprint) = fingerprint else {
			return Join::NotAGuest;
		};
		// The owner's device opens a second screen beside its stream. It is no guest: it needs no
		// place, and only one runs at a time, so a second one replaces the first.
		if second_screen {
			if Some(fingerprint) != owner || !active.owner_connected() {
				tracing::info!("Device {name} asks for a second screen, but it does not stream the game.");
				return Join::NotAGuest;
			}
			let previous = active.second_screen_of(fingerprint);
			if guard.pending_guest().is_some() {
				return Join::Busy;
			}
			if let Some(previous) = previous {
				previous.end(SessionShutdownReason::GuestLeft);
			}
			let id = guard.guest_list.next_id();
			let (keys_tx, _) = watch::channel(keys.clone());
			guard.pending_guest = Some(PendingGuest {
				id,
				name: name.to_string(),
				permission: None,
				keys_tx,
				contexts: None,
				since: std::time::Instant::now(),
				permissions,
				media: GuestMedia::Full,
				gamepad: None,
				fingerprint: fingerprint.to_string(),
				second_screen: true,
			});
			tracing::info!("Device {name} opens a second screen, as number {id}.");
			return Join::Joins;
		}
		// A device the owner refused does not get the game, also while the owner's is away.
		if guard.control_config.guest_join != GuestJoin::Off
			&& Some(fingerprint) != owner
			&& guard.guest_list.is_blocked(fingerprint)
		{
			tracing::info!("Device {name} cannot resume the running game: {}.", refusal::REVOKED);
			return Join::Refused(refusal::REVOKED);
		}
		let policy = guard.control_config.guest_join;
		if Some(fingerprint) == owner || moved_here || owner.is_none() {
			return Join::NotAGuest;
		}
		// With guests, the game stays the owner's while its device is away, as in Rubylight: only
		// the owner's device resumes it, and another device takes it over only with Continue
		// here. Without guests, a device takes it over as before.
		if !active.owner_connected() && policy == GuestJoin::Off {
			return Join::NotAGuest;
		}
		guard.expire_guests();
		let default = guard.control_config.guest_permission;
		let admission = guard
			.guest_list
			.admit(policy, fingerprint, name, default, SystemTime::now());
		let (id, permission) = match admission {
			Admission::Join { id, permission } => (id, permission),
			Admission::Wait { id, answer } => {
				tracing::info!("Device {name} asks to join the running game; the owner answers.");
				return Join::Wait { id, answer };
			},
			Admission::Refused(why) => {
				tracing::info!("Device {name} cannot join the running game: {why}.");
				return Join::Refused(why);
			},
		};
		// One RTSP handshake at a time: another device's that runs goes first.
		if guard.pending_guest().is_some_and(|pending| pending.id != id) {
			tracing::trace!("Device {name} waits for another device's handshake.");
			return Join::Busy;
		}
		let (keys_tx, _) = watch::channel(keys.clone());
		guard.last_failures.remove(fingerprint);
		guard.pending_guest = Some(PendingGuest {
			id,
			name: name.to_string(),
			permission,
			keys_tx,
			contexts: None,
			since: std::time::Instant::now(),
			permissions,
			media,
			gamepad,
			fingerprint: fingerprint.to_string(),
			second_screen: false,
		});
		tracing::info!("Device {name} joins the running game as number {id}.");
		Join::Joins
	}

	/// Nobody answered the join of device `id` in time. Whether it still waited.
	pub(crate) async fn give_up_join(&self, id: u32) -> bool {
		let gave_up = self.inner.lock().await.guest_list.give_up(id);
		if gave_up {
			tracing::info!("Nobody answered the join of device {id}.");
		}
		gave_up
	}

	/// What happens when another device joins the running game.
	/// Whether the microphone of the device of `fingerprint` reaches the host while another
	/// device's plays.
	pub(crate) async fn microphone_busy(&self, fingerprint: &str) -> bool {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return false;
		};
		if guard.session_client.as_deref() == Some(fingerprint) {
			return active.microphone_busy(Some(crate::session::OWNER_MICROPHONE));
		}
		let microphone = active.guest_of(fingerprint).and_then(|link| link.microphone);
		active.microphone_busy(microphone)
	}

	/// The curtain over the start of the app, once its stream runs.
	pub(crate) async fn launch_curtain(
		&self,
	) -> Option<Arc<crate::session::stream::control::launch_curtain::LaunchCurtain>> {
		match self.inner.lock().await.session.as_ref() {
			Some(SessionState::Active(active)) => Some(active.launch_curtain()),
			_ => None,
		}
	}

	/// The names of the server commands, in order.
	pub(crate) async fn server_commands(&self) -> Vec<String> {
		self.inner
			.lock()
			.await
			.control_config
			.commands
			.iter()
			.map(|command| command.name.clone())
			.collect()
	}

	/// The running game's Quick Suspend for device `caller`: `Err` while the setting is off,
	/// `Ok(None)` without a running game.
	pub(crate) async fn quick_suspend(&self, caller: &str) -> Result<Option<SuspendHandle>, ()> {
		let guard = self.inner.lock().await;
		if !guard.control_config.quick_suspend {
			return Err(());
		}
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return Ok(None);
		};
		Ok(Some(SuspendHandle {
			quick_suspend: active.quick_suspend(),
			owner: guard.session_client.as_deref() == Some(caller),
			guests: active.guests_streaming(),
			app_title: active.context().application.title.clone(),
			owner_device: guard.session_client.clone(),
		}))
	}

	/// The night mode switch of the stream of device `caller`, while it streams the running game.
	pub(crate) async fn night_mode(&self, caller: &str) -> Option<Arc<crate::session::stream::audio::StreamAudio>> {
		use crate::session::stream::audio::OWNER_SLOT;
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return None;
		};
		let slot = if guard.session_client.as_deref() == Some(caller) {
			OWNER_SLOT
		} else {
			active.guest_of(caller)?.id
		};
		active.nights().get(slot)
	}

	/// How device `caller` streams the running game: `Some(true)` as its owner, `Some(false)` as a
	/// guest, `None` not at all.
	pub(crate) async fn stream_role(&self, caller: &str) -> Option<bool> {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return None;
		};
		if guard.session_client.as_deref() == Some(caller) {
			Some(true)
		} else {
			active.guest_of(caller).map(|_| false)
		}
	}

	/// The port of the video stream.
	pub(crate) async fn video_port(&self) -> u16 {
		self.inner.lock().await.video_config.port
	}

	/// The video's FEC share in percent, and the largest video packet by configuration (0: any).
	pub(crate) async fn fec_share_and_packet_cap(&self) -> (u8, usize) {
		let guard = self.inner.lock().await;
		(guard.video_config.fec_percentage, guard.video_config.max_packet_size)
	}

	/// The video of the owner's stream, while it runs.
	pub(crate) async fn owner_video(&self) -> Option<crate::session::stream::video::VideoStreamHandle> {
		match self.inner.lock().await.session.as_ref() {
			Some(SessionState::Active(active)) => Some(active.video()),
			_ => None,
		}
	}

	/// What is wrong with the stream of `caller` now, by Stream Doctor's names, the most
	/// disruptive first.
	pub(crate) async fn stream_problems(&self, caller: &str) -> Vec<&'static str> {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return Vec::new();
		};
		if guard.session_client.as_deref() == Some(caller) {
			active.problems(None)
		} else {
			active
				.guest_of(caller)
				.map_or_else(Vec::new, |guest| active.problems(Some(&guest)))
		}
	}

	/// The video FEC share of the streams, in percent.
	pub(crate) async fn fec_percentage(&self) -> u8 {
		self.inner.lock().await.video_config.fec_percentage
	}

	/// Give the owner's streams to `dvr`, at the start.
	pub fn set_dvr(&self, dvr: Arc<crate::dvr::Dvr>) {
		match self.inner.try_lock() {
			Ok(mut inner) => inner.dvr = Some(dvr),
			Err(_) => tracing::warn!("Failed to set up the DVR: the session manager is busy."),
		}
	}

	/// The DVR, once it is set.
	pub async fn dvr(&self) -> Option<Arc<crate::dvr::Dvr>> {
		self.inner.lock().await.dvr.clone()
	}

	/// Let the owner attach USB devices through `usb`, at the start.
	pub fn set_usb(&self, usb: Arc<crate::usb::UsbHost>) {
		match self.inner.try_lock() {
			Ok(mut inner) => inner.usb = Some(usb),
			Err(_) => tracing::warn!("Failed to set up USB forwarding: the session manager is busy."),
		}
	}

	/// USB forwarding, while clients can use it.
	pub(crate) async fn usb(&self) -> Option<Arc<crate::usb::UsbHost>> {
		self.inner.lock().await.usb.clone().filter(|usb| usb.offered())
	}

	/// Whether the host measures HDR pictures.
	pub(crate) async fn dynamic_hdr_on(&self) -> bool {
		self.inner.lock().await.video_config.dynamic_hdr
	}

	/// Whether the setting of Quick Suspend is on.
	pub(crate) async fn quick_suspend_on(&self) -> bool {
		self.inner.lock().await.control_config.quick_suspend
	}

	pub(crate) async fn guest_join(&self) -> crate::session::stream::control::GuestJoin {
		self.inner.lock().await.control_config.guest_join
	}

	/// End the places of the guests whose time ended.
	pub(crate) async fn expire_guests(&self) {
		self.inner.lock().await.expire_guests();
	}

	/// Why the host ended the stream of device `fingerprint`, if it did (`/serverinfo`).
	/// The running session's compositor, for its clipboard.
	pub(crate) async fn compositor(&self) -> Option<crate::session::compositor::input::CompositorInput> {
		match self.inner.lock().await.session.as_ref() {
			Some(SessionState::Active(active)) => Some(active.compositor()),
			_ => None,
		}
	}

	/// The bitrate of `caller`'s stream: the owner's or a guest's. Without one, the owner's for
	/// `/serverinfo`, and none for `/bitrate` (`streaming`).
	pub(crate) async fn http_bitrate(
		&self,
		caller: Option<&str>,
		streaming: bool,
	) -> Option<crate::session::stream::video::http_bitrate::HttpBitrate> {
		let guard = self.inner.lock().await;
		let Some(SessionState::Active(active)) = guard.session.as_ref() else {
			return None;
		};
		let owner = caller.is_some() && guard.session_client.as_deref() == caller;
		if !owner && let Some(guest) = caller.and_then(|caller| active.guest_of(caller)) {
			return Some(guest.video.http_bitrate().clone());
		}
		(owner || !streaming).then(|| active.http_bitrate())
	}

	pub(crate) async fn last_failure(&self, fingerprint: &str) -> Option<&'static str> {
		self.inner.lock().await.last_failures.get(fingerprint).copied()
	}

	/// The guest list as device `caller` sees it; `name` names a device by its fingerprint.
	pub(crate) async fn guests(&self, caller: &str, name: impl Fn(&str) -> String) -> guest_list::GuestsView {
		let mut guard = self.inner.lock().await;
		guard.expire_guests();
		let active = match guard.session.as_ref() {
			Some(SessionState::Active(active)) => Some(active),
			_ => None,
		};
		let places = guard.guest_list.places();
		let guests = places
			.iter()
			.map(|place| guest_list::GuestView {
				id: place.id,
				name: place.name.clone(),
				permission: place.permission.as_str(),
				streaming: active.is_some_and(|active| active.guest(place.id).is_some()),
				since: guest_list::unix_seconds(place.since),
				expires: place.expires.map(guest_list::unix_seconds),
			})
			.collect();
		let holder = active.map_or(OWNER, |active| active.pointer_holder());
		guest_list::GuestsView::new(
			guard.control_config.guest_join,
			guard.control_config.guest_permission,
			guard.session.is_some() && guard.session_client.as_deref() == Some(caller),
			places
				.iter()
				.find(|place| place.fingerprint == caller)
				.map(|place| place.id),
			guard.session.as_ref().and(guard.session_client.as_deref()).map(name),
			(holder != OWNER).then_some(holder),
			guests,
			guard.guest_list.waiting(),
		)
	}

	/// Device `caller` acts on the guest list. Returns when the time of a guest let in ends, if
	/// it does.
	pub(crate) async fn guest_action(
		&self,
		caller: &str,
		action: guest_list::Action,
	) -> Result<Option<SystemTime>, guest_list::ActionError> {
		use guest_list::{Action, ActionError};
		let mut guard = self.inner.lock().await;
		if guard.session.is_none() {
			return Err(ActionError::NoGame);
		}
		if guard.session_client.as_deref() != Some(caller) {
			return Err(ActionError::NotOwner);
		}
		guard.expire_guests();
		match action {
			Action::Approve {
				id,
				permission,
				seconds,
			} => {
				let permission = permission.unwrap_or(guard.control_config.guest_permission);
				let place = guard.guest_list.approve(id, permission, seconds, SystemTime::now())?;
				tracing::info!("The owner lets {} in with the {permission:?} permission.", place.name);
				return Ok(place.expires);
			},
			Action::Deny(id) => {
				guard.guest_list.deny(id)?;
				tracing::info!("The owner does not let device {id} in.");
			},
			Action::Kick(id) => {
				let place = guard.guest_list.kick(id)?;
				guard.end_guest(place.id, place.fingerprint, refusal::KICKED);
			},
			Action::Revoke(id) => {
				let fingerprint = guard.guest_list.revoke(id)?;
				guard.end_guest(id, fingerprint, refusal::REVOKED);
			},
			Action::Permission { id, permission } => {
				guard.guest_list.set_permission(id, permission)?;
				tracing::info!("Guest {id} now has the {permission:?} permission.");
				if let Some(SessionState::Active(active)) = guard.session.as_ref()
					&& let Some(link) = active.guest(id)
				{
					link.input.set_permissions(link.device_input & permission.input());
				}
			},
			Action::KeyboardMouse(id) => {
				let Some(SessionState::Active(active)) = guard.session.as_ref() else {
					return Err(ActionError::NoGame);
				};
				match id {
					None => active.give_pointer(OWNER),
					Some(id) => {
						guard.guest_list.place(id).ok_or(ListError::NotFound)?;
						let link = active
							.guest(id)
							.ok_or(ListError::Invalid("That guest does not stream now."))?;
						if link.input.permissions().load(Ordering::Relaxed) & Permissions::MOUSE == 0 {
							return Err(ListError::Invalid("That guest may not use the keyboard and mouse.").into());
						}
						active.give_pointer(id);
					},
				}
			},
		}
		Ok(None)
	}

	/// Store keys from `/resume` until RTSP PLAY activates them.
	/// The running client keeps its keys until then because ANNOUNCE can reject the new client.
	pub(crate) async fn stage_resume_keys(&self, keys: SessionKeyData) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;
		let inner = &mut *guard;
		// The owner's handshake follows; a guest's that did not end is given up.
		if let Some(guest) = inner.pending_guest.take() {
			tracing::info!("The owner resumes; guest {} does not join.", guest.name());
		}

		if inner.stop.is_shutdown_triggered() {
			tracing::warn!("Session is shutting down; rejecting resume.");
			return Err(());
		}

		let Some(SessionState::Active(active)) = inner.session.as_mut() else {
			tracing::warn!("No active streaming session to resume.");
			return Err(());
		};

		if inner.keys_tx.is_none() {
			tracing::warn!("Active streaming session has no key sender; rejecting resume.");
			return Err(());
		}

		active.resume.stage(keys);
		Ok(())
	}
}

/// Spawn a watchdog task to monitor the session for unexpected shutdowns.
fn spawn_session_watchdog(inner: &Arc<Mutex<SessionManagerInner>>, guard: &mut SessionManagerInner) {
	if guard.stop_watcher.is_some() {
		tracing::error!("Session watchdog already running, not spawning another.");
		return;
	}

	let inner = inner.clone();
	let stop = guard.stop.clone();
	let shutdown = guard.shutdown.clone();
	// Hold the application's shutdown open until the session has fully stopped:
	// the process exits once it completes, and exiting while the session's
	// threads are still tearing down (the encoder's Vulkan device, the
	// compositor's GL renderer) crashes in NVIDIA's exit handlers.
	let delay = shutdown
		.delay_shutdown_token()
		.inspect_err(|e| tracing::warn!("Failed to delay shutdown for the session: {e:?}"))
		.ok();
	let handle = tokio::spawn(async move {
		tokio::select! {
			reason = stop.wait_shutdown_triggered() => {
				if reason == SessionShutdownReason::UserStopped {
					tracing::info!("Session shutdown requested by user.");
				} else {
					tracing::warn!("Session stopped unexpectedly (reason: {reason:?}), waiting for new session.");
				}
			},
			_ = shutdown.wait_shutdown_triggered() => {
				tracing::debug!("Global shutdown triggered, stopping active session.");
				let _ = stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
			},
		}

		// First drop the session so that the application exits as soon as possible.
		// `reset_session` aborts the watchdog's handle, and this task is the
		// watchdog: detach the handle first, or the abort would cancel the wait
		// below.
		let session = {
			let mut guard = inner.lock().await;
			drop(guard.stop_watcher.take());
			guard.reset_session()
		};
		// Dropping the session can take as long as the sandbox's stop timeout: do it without the lock.
		drop(session);

		// Then wait for the session to shut down.
		let timeout = std::time::Duration::from_secs(SESSION_SHUTDOWN_TIMEOUT_SECS);
		if tokio::time::timeout(timeout, stop.wait_shutdown_complete())
			.await
			.is_err()
		{
			tracing::error!("Session shutdown timed out after {SESSION_SHUTDOWN_TIMEOUT_SECS}s.");
		}
		drop(delay);
	});
	guard.stop_watcher = Some(handle);
}

/// Wait for the session to shut down within the given timeout.
///
/// If the session does not shut down in time, triggers a global application
/// shutdown to prevent orphaned tasks and resource leaks.
async fn wait_for_session_shutdown(
	stop: &ShutdownManager<SessionShutdownReason>,
	shutdown: &ShutdownManager<ShutdownReason>,
	timeout_secs: u64,
) -> Result<(), ()> {
	match tokio::time::timeout(
		std::time::Duration::from_secs(timeout_secs),
		stop.wait_shutdown_complete(),
	)
	.await
	{
		Ok(_) => Ok(()),
		Err(_) => {
			tracing::error!("Session shutdown timed out after {timeout_secs}s — triggering application shutdown.");
			let _ = shutdown.trigger_shutdown(ShutdownReason::SessionManagerShutdown);
			Err(())
		},
	}
}

/// A browser's request to stream.
/// The WAVE channel mask of a layout, as Moonlight sends it.
fn channel_mask(channels: AudioChannels) -> u32 {
	match channels {
		AudioChannels::Stereo => 0x3,
		AudioChannels::Surround51 => 0x3f,
		AudioChannels::Surround71 => 0x63f,
		AudioChannels::Surround714 => 0x2d63f,
	}
}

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
	pub audio_channels: crate::session::stream::audio::AudioChannels,
}

/// The running game's Quick Suspend, as a device sees it.
pub(crate) struct SuspendHandle {
	pub quick_suspend: Arc<crate::session::quick_suspend::QuickSuspend>,
	/// Whether the device plays the game.
	pub owner: bool,
	/// Whether guests stream.
	pub guests: bool,
	pub app_title: String,
	/// The fingerprint of the device that plays.
	pub owner_device: Option<String>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_device_the_stream_moved_to_keeps_the_move() {
		let moved = StreamMove {
			from: Some("a".into()),
			to: "b".into(),
			since: SystemTime::UNIX_EPOCH,
		};
		assert!(moved.kept_by(Some("b")));
		assert!(!moved.kept_by(Some("a")));
		assert!(!moved.kept_by(Some("c")));
		assert!(!moved.kept_by(None));
	}
}
