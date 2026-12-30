use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use async_shutdown::ShutdownManager;
use tokio::sync::{Mutex, broadcast, watch};

use super::current::{CurrentSession, SessionState};
use super::handshake::GuestHandshake;
use super::{ActiveSession, InitializedSession, SessionContext, SessionKeyData, SessionKeys};
use crate::ShutdownReason;
use crate::clients::Permissions;
use crate::config::Config;
use crate::gpu::GpuContext;
use crate::sandbox::SandboxConfig;
use crate::session::browser::{BrowserStream, BrowserStreamRequest};
use crate::session::compositor::CompositorConfig;
use crate::session::guest_list::{self, Admission, Answer, GuestList, ListError, refusal};
use crate::session::stream::audio::{AudioStreamConfig, AudioStreamContext};
use crate::session::stream::cipher::SessionCiphers;
use crate::session::stream::control::guests::GuestMedia;
use crate::session::stream::control::input::pointer::OWNER;
use crate::session::stream::control::{ControlStreamConfig, GuestJoin};
use crate::session::stream::video::{StatsSender, StreamEvent, StreamInfo, VideoStreamConfig, VideoStreamContext};

const SESSION_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

/// Why the session rejected an RTSP ANNOUNCE.
#[derive(Debug)]
pub(crate) enum StreamContextError {
	ResumeMismatch(String),
	Rejected,
}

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

/// A snapshot of the current session.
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

impl From<&Config> for SessionSettings {
	fn from(config: &Config) -> Self {
		Self {
			compositor: config.compositor.clone(),
			video: config.stream.video.clone(),
			audio: config.stream.audio.clone(),
			control: config.stream.control.clone(),
			stream_timeout: config.stream.timeout,
			inhibit_sleep: config.inhibit_sleep,
			sandbox: config.sandbox.clone(),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// Session manager is shutting down.
	ManagerShutdown,
	/// The session was stopped by the user.
	UserStopped,
	/// The launched application exited.
	ApplicationStopped,
	/// The launched application exited right after its start.
	ApplicationFailed,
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
	/// The settings of the next session.
	settings: SessionSettings,

	/// The Vulkan objects every session shares (see `crate::gpu`).
	gpu: GpuContext,

	/// Names the sessions' systemd unit and audio socket directory.
	session_name: String,

	/// Address to bind streams to.
	address: String,

	/// The current session, if any.
	session: Option<CurrentSession>,

	/// How many sessions there were.
	sessions: u64,

	/// Broadcast sender for per-frame encoding statistics.
	stats_tx: StatsSender,

	/// The guests of the running game. The devices that the owner blocked outlive it.
	guest_list: GuestList,

	/// Why each device's stream of the game ended, when the host ended it (it was removed, or
	/// the game ended), for `/serverinfo`; until the device streams again.
	last_failures: HashMap<String, &'static str>,

	/// The DVR, which takes the owner's streams.
	dvr: Option<Arc<crate::dvr::Dvr>>,

	/// USB forwarding, for the owner.
	usb: Option<Arc<crate::usb::UsbHost>>,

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
}

impl SessionManagerInner {
	/// The session whose streams run, if any.
	fn active(&self) -> Option<&ActiveSession> {
		self.session.as_ref()?.active()
	}

	/// The device that streams the session, if it is known.
	fn owner(&self) -> Option<&str> {
		self.session.as_ref()?.owner.as_deref()
	}

	fn is_owner(&self, caller: &str) -> bool {
		self.owner() == Some(caller)
	}

	/// The current session, while it is still session `number`.
	fn session(&mut self, number: u64) -> Option<&mut CurrentSession> {
		self.session.as_mut().filter(|session| session.number == number)
	}

	/// Forget the session. The caller ends it ([`CurrentSession::end`]) after it released the lock,
	/// because that can block.
	#[must_use = "the session has to end, after the lock is released"]
	fn take_session(&mut self) -> Option<CurrentSession> {
		let mut session = self.session.take()?;
		if let Some(watchdog) = session.watchdog.take() {
			watchdog.abort();
		}
		if let Some(dvr) = &self.dvr {
			dvr.untap();
		}
		// What devices were told about this game is old news now; its guests learn it ended.
		self.last_failures.clear();
		for fingerprint in self.guest_list.end_game() {
			self.last_failures.insert(fingerprint, refusal::GAME_OVER);
		}
		Some(session)
	}

	/// End guest `id`'s streams, if they run, and tell its device `why`.
	fn end_guest(&mut self, id: u32, fingerprint: String, why: &'static str) {
		if let Some(active) = self.session.as_mut().and_then(CurrentSession::active_mut) {
			if let Some(link) = active.guest(id) {
				tracing::info!("Guest {} leaves the game: {why}.", link.name);
				link.end(SessionShutdownReason::GuestRemoved);
			}
			active.guest_handshake.take_if(|guest| guest.id == id);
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
		let Some(session) = &mut self.session else {
			return;
		};
		if let Some(watchdog) = session.watchdog.take() {
			watchdog.abort();
		}
		tracing::debug!("Stopping active session before shutdown.");
		let _ = session.stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
		// Wait until shutdown completed.
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.block_on(session.stop.wait_shutdown_complete());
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
	pub fn new(
		settings: SessionSettings,
		address: String,
		session_name: &str,
		gpu: GpuContext,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let trigger_token = shutdown.trigger_shutdown_token(ShutdownReason::SessionManagerShutdown);
		let delay_token = shutdown.delay_shutdown_token().map_err(|e| {
			tracing::error!("Failed to create delay shutdown token: {e:?}");
		})?;

		let inner = SessionManagerInner {
			settings,
			gpu,
			session_name: session_name.to_string(),
			address,
			session: None,
			sessions: 0,
			stats_tx: StatsSender::new(256),
			guest_list: GuestList::default(),
			last_failures: HashMap::new(),
			dvr: None,
			usb: None,
			shutdown,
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
		if let Some(active) = self.inner.lock().await.active() {
			active.controls.video.trigger();
			active.controls.audio_start.trigger();
		}
	}

	/// Set the video and audio stream contexts after receiving RTSP ANNOUNCE.
	pub async fn set_stream_context(
		&self,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), ()> {
		self.announce_streams(video, audio, ciphers).await.map_err(|_| ())
	}

	pub(crate) async fn announce_streams(
		&self,
		mut video: VideoStreamContext,
		mut audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), StreamContextError> {
		let mut guard = self.inner.lock().await;
		let inner = &mut *guard;
		let Some(current) = inner.session.as_mut() else {
			tracing::warn!("SetStreamContext rejected: no active session");
			return Err(StreamContextError::Rejected);
		};
		match &mut current.state {
			SessionState::Launched { session, announced } => {
				tracing::debug!("Stream contexts received via RTSP ANNOUNCE.");
				// The DVR takes the owner's stream.
				if let Some(dvr) = &inner.dvr {
					dvr.tap_streams(&session.context().application.title, &mut video, &mut audio);
				}
				*announced = Some(Box::new((video, audio)));
				// The streams read the ciphers with the keys.
				current
					.keys_tx
					.send_if_modified(|keys| std::mem::replace(&mut keys.ciphers, ciphers) != ciphers);
				Ok(())
			},
			SessionState::Active(active) => active.announce(video, audio, ciphers),
			SessionState::Initialized(_) | SessionState::Changing => {
				tracing::warn!("SetStreamContext rejected: session not yet launched");
				Err(StreamContextError::Rejected)
			},
		}
	}

	/// A snapshot of the current session, if there is one.
	pub async fn status(&self) -> Option<SessionStatus> {
		let guard = self.inner.lock().await;
		let session = guard.session.as_ref()?;
		Some(SessionStatus {
			phase: session.phase(),
			context: session.context()?.clone(),
			client: session.owner.clone(),
			started: session.started,
			stream: self.stats_tx.join().0,
			browser_rejoin: session.active().is_some_and(ActiveSession::browser_can_rejoin),
			moved: session.moved.clone(),
		})
	}

	/// The resume of `fingerprint` was refused: if the stream was moving to it, the move failed,
	/// and the device that had the session has it again.
	pub(crate) async fn resume_refused(&self, fingerprint: Option<&str>) {
		if let Some(session) = &mut self.inner.lock().await.session
			&& session.moved.take_if(|moved| moved.kept_by(fingerprint)).is_some()
		{
			tracing::info!("The device that continues here could not resume; the move is dropped.");
		}
	}

	/// Continue here: the stream of the session's device ends, the app keeps running, and the
	/// session notes that the stream moved to `to`, which resumes it next. `None` when there is no
	/// session; the session's status otherwise.
	pub(crate) async fn continue_here(&self, to: &str) -> Option<SessionStatus> {
		if let Some(session) = &mut self.inner.lock().await.session
			&& session.owner.as_deref() != Some(to)
		{
			tracing::info!("Another device continues the session here; ending the current device's stream.");
			if let Some(active) = session.active() {
				active.end_gamestream_stream();
			}
			session.moved = Some(StreamMove {
				from: session.owner.clone(),
				to: to.to_string(),
				since: SystemTime::now(),
			});
		}
		self.status().await
	}

	/// End the stream of the device that plays; the game runs on, and the device may resume it.
	pub(crate) async fn end_client_stream(&self) {
		let guard = self.inner.lock().await;
		if let Some(active) = guard.active() {
			active.end_gamestream_stream();
		}
	}

	/// The device that streams the session now, and what it may do.
	pub(crate) async fn set_session_client(&self, fingerprint: Option<String>, permissions: Permissions) {
		let mut guard = self.inner.lock().await;
		let inner = &mut *guard;
		let Some(session) = &mut inner.session else {
			return;
		};
		session.moved.take_if(|moved| !moved.kept_by(fingerprint.as_deref()));
		if let Some(fingerprint) = &fingerprint {
			inner.last_failures.remove(fingerprint);
		}
		session.owner = fingerprint;
		session
			.input_permissions
			.store(permissions.0 & Permissions::STREAM, Ordering::Relaxed);
	}

	/// Replace the settings that sessions are created with. A running session keeps its settings.
	pub async fn update_settings(&self, settings: SessionSettings) {
		self.inner.lock().await.settings = settings;
	}

	/// Get the current session context if there is an active session; otherwise return `None`.
	pub async fn get_session_context(&self) -> Result<Option<SessionContext>, ()> {
		let guard = self.inner.lock().await;
		Ok(guard.session.as_ref().and_then(|session| session.context()).cloned())
	}

	/// Initialize a new session with the provided context.
	///
	/// The session is not launched until `launch_session` is called.
	pub async fn initialize_session(&self, mut context: SessionContext) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;

		if guard.session.is_some() {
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
		let (keys_tx, rx) = watch::channel(session_keys);
		context.keys = SessionKeys::Rx(rx);

		let stop = ShutdownManager::new();
		// Until a device is known (the browser, or a launch without a certificate), any input.
		let input_permissions = Arc::new(AtomicU32::new(Permissions::SESSION));
		let session = InitializedSession::new(
			guard.settings.clone(),
			guard.address.clone(),
			context,
			guard.session_name.clone(),
			guard.gpu.clone(),
			stop.clone(),
			guard.stats_tx.clone(),
			input_permissions.clone(),
		)
		.await;
		let Ok(session) = session else {
			// The parts that did start stop.
			let _ = stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
			return Err(());
		};
		guard.sessions += 1;
		let number = guard.sessions;
		guard.session = Some(CurrentSession {
			number,
			state: SessionState::Initialized(Box::new(session)),
			watchdog: Some(spawn_session_watchdog(
				self.inner.clone(),
				number,
				stop.clone(),
				guard.shutdown.clone(),
			)),
			stop,
			keys_tx,
			owner: None,
			moved: None,
			input_permissions,
			started: SystemTime::now(),
		});
		tracing::info!("Session initialized successfully, waiting to be launched.");
		Ok(())
	}

	/// Launch the session by starting the compositor and application, but don't start streams until RTSP ANNOUNCE is received.
	pub async fn launch_session(&self) -> Result<(), ()> {
		let (number, stop, session) = {
			let mut guard = self.inner.lock().await;
			let Some(current) = &mut guard.session else {
				tracing::warn!("LaunchSession rejected: no active session");
				return Err(());
			};
			match std::mem::replace(&mut current.state, SessionState::Changing) {
				SessionState::Initialized(session) => (current.number, current.stop.clone(), session),
				state => {
					current.state = state;
					tracing::warn!("LaunchSession rejected: session already launched");
					return Err(());
				},
			}
		};

		tracing::info!("Launching session (starting compositor and app).");
		let launched = tokio::select! {
			launched = session.launch() => launched,
			_ = stop.wait_shutdown_triggered() => Err(()),
		};
		let mut guard = self.inner.lock().await;
		match (launched, guard.session(number)) {
			(Ok(session), Some(current)) => {
				current.state = SessionState::Launched {
					session: Box::new(session),
					announced: None,
				};
				tracing::info!("Session launched successfully, waiting for RTSP ANNOUNCE.");
				Ok(())
			},
			// It was stopped while it launched.
			(launched, None) => {
				drop(guard);
				drop(launched);
				tracing::info!("The session stopped while it launched.");
				Err(())
			},
			(Err(()), Some(_)) => {
				let session = guard.take_session();
				drop(guard);
				session.map(|session| session.end(SessionShutdownReason::ApplicationStopped));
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
		let mut guard = self.inner.lock().await;
		let inner = &mut *guard;
		let Some(current) = &mut inner.session else {
			tracing::warn!("StartSession rejected: no active session");
			return Err(());
		};
		let (session, (video, audio)) = match std::mem::replace(&mut current.state, SessionState::Changing) {
			SessionState::Launched {
				session,
				announced: Some(streams),
			} => (session, *streams),
			SessionState::Active(mut active) => {
				let played = active.play(&current.keys_tx, &current.stop);
				current.state = SessionState::Active(active);
				return played;
			},
			state => {
				current.state = state;
				tracing::warn!(
					"StartSession rejected: the session is not launched, or no client announced its streams"
				);
				return Err(());
			},
		};

		tracing::info!("Starting session streams.");
		let started = session
			.start(&inner.settings, video, audio, current.stop.clone(), inner.usb.clone())
			.await;
		match started {
			Ok(active) => {
				current.state = SessionState::Active(Box::new(active));
				Ok(())
			},
			Err(()) => {
				let session = guard.take_session();
				drop(guard);
				session.map(|session| session.end(SessionShutdownReason::ManagerShutdown));
				tracing::error!("Failed to start session streams.");
				Err(())
			},
		}
	}

	/// A guest's quit: the guest of device `caller` leaves, and the game, which another device
	/// started, runs on. `false` when the caller did not join the game as a guest.
	pub(crate) async fn leave_as_guest(&self, caller: &str) -> bool {
		let guard = self.inner.lock().await;
		if guard.is_owner(caller) {
			return false;
		}
		let Some(active) = guard.active() else {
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
		let active = guard.active()?;
		active
			.second_screen_of(caller)
			.map(|link| link.video.http_bitrate().clone())
	}

	/// The device of `caller` quits its second screen: its streams end, and the game runs on.
	/// Whether it had one.
	pub(crate) async fn leave_second_screen(&self, caller: &str) -> bool {
		let guard = self.inner.lock().await;
		let Some(active) = guard.active() else {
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

	/// Stop the session, also one that still launches.
	pub async fn stop_session(&self) -> Result<(), ()> {
		let (session, shutdown) = {
			let mut guard = self.inner.lock().await;
			let Some(session) = guard.take_session() else {
				return Ok(());
			};
			(session, guard.shutdown.clone())
		};
		let stop = session.end(SessionShutdownReason::UserStopped);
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
				Some(session) => match session.active() {
					Some(active) if active.browser_can_rejoin() => true,
					Some(_) => return Err("Another device streams now. Stop that stream first.".to_string()),
					None => return Err("A client is starting a session. Try again in a moment.".to_string()),
				},
			}
		};

		if !joining {
			self.start_browser_session(&request).await?;
		}

		let mut guard = self.inner.lock().await;
		let Some(session) = &mut guard.session else {
			return Err("The session stopped before the browser could attach.".to_string());
		};
		let stop = session.stop.clone();
		match session.active_mut() {
			Some(active) => active.attach_browser(&request.codecs, &request.codecs_10bit, request.bitrate, stop),
			None => Err("The session stopped before the browser could attach.".to_string()),
		}
	}

	/// Start a session for a browser, through all of a Moonlight client's steps.
	async fn start_browser_session(&self, request: &BrowserStreamRequest) -> Result<(), String> {
		let failed = "The session failed to start. The log of Moonshine says why.";
		let (video, audio) = request.streams()?;
		self.initialize_session(request.session_context())
			.await
			.map_err(|()| failed)?;

		let launched = tokio::time::timeout(
			std::time::Duration::from_secs(crate::session::APP_LAUNCH_HTTP_TIMEOUT_SECS),
			self.launch_session(),
		)
		.await;
		if !matches!(launched, Ok(Ok(()))) {
			let _ = self.stop_session().await;
			return Err("The application failed to start. The log of Moonshine says why.".to_string());
		}

		// A browser gets plain media; a Moonlight client that takes over sends its own ciphers.
		if self
			.set_stream_context(video, audio, SessionCiphers::default())
			.await
			.is_err()
			|| self.start_session().await.is_err()
		{
			let _ = self.stop_session().await;
			return Err(failed.to_string());
		}
		Ok(())
	}

	/// The stream IDs of the client whose RTSP handshake runs: a joining guest's, or else those of
	/// the client that launched or resumed the session last, also of one that resumes it now.
	pub(crate) async fn client_ids(&self) -> Option<crate::session::stream::client_ids::ClientIds> {
		let mut guard = self.inner.lock().await;
		let session = guard.session.as_mut()?;
		let joining = session.active_mut().and_then(ActiveSession::handshake_ids);
		Some(joining.unwrap_or_else(|| session.keys_tx.borrow().ids))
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
		let mut guard = self.inner.lock().await;
		let inner = &mut *guard;
		let (Some(session), Some(fingerprint)) = (&mut inner.session, fingerprint) else {
			return Join::NotAGuest;
		};
		let moved_here = (session.moved.as_ref()).is_some_and(|moved| moved.kept_by(Some(fingerprint)));
		let has_owner = session.owner.is_some();
		let is_owner = session.owner.as_deref() == Some(fingerprint);
		let Some(active) = session.active_mut() else {
			return Join::NotAGuest;
		};
		let owner_connected = active.owner_connected();
		// The owner's device opens a second screen beside its stream. It is no guest: it needs no
		// place, and only one runs at a time, so a second one replaces the first.
		if choices.second_screen {
			if !is_owner || !owner_connected {
				tracing::info!("Device {name} asks for a second screen, but it does not stream the game.");
				return Join::NotAGuest;
			}
			if active.guest_handshake().is_some() {
				return Join::Busy;
			}
			if let Some(previous) = active.second_screen_of(fingerprint) {
				previous.end(SessionShutdownReason::GuestLeft);
			}
			let id = inner.guest_list.next_id();
			let choices = GuestChoices {
				media: GuestMedia::Full,
				gamepad: None,
				second_screen: true,
			};
			active.guest_handshake = Some(GuestHandshake::new(
				id,
				name,
				None,
				permissions,
				fingerprint,
				choices,
				keys,
			));
			tracing::info!("Device {name} opens a second screen, as number {id}.");
			return Join::Joins;
		}
		// A device the owner refused does not get the game, also while the owner's is away.
		let policy = inner.settings.control.guest_join;
		if policy != GuestJoin::Off && !is_owner && inner.guest_list.is_blocked(fingerprint) {
			tracing::info!("Device {name} cannot resume the running game: {}.", refusal::REVOKED);
			return Join::Refused(refusal::REVOKED);
		}
		if is_owner || moved_here || !has_owner {
			return Join::NotAGuest;
		}
		// With guests, the game stays the owner's while its device is away, as in Rubylight: only
		// the owner's device resumes it, and another device takes it over only with Continue
		// here. Without guests, a device takes it over as before.
		if !owner_connected && policy == GuestJoin::Off {
			return Join::NotAGuest;
		}
		guard.expire_guests();
		let default = guard.settings.control.guest_permission;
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
		let Some(active) = guard.session.as_mut().and_then(CurrentSession::active_mut) else {
			return Join::NotAGuest;
		};
		// One RTSP handshake at a time: another device's that runs goes first.
		if active.guest_handshake().is_some_and(|guest| guest.id != id) {
			tracing::trace!("Device {name} waits for another device's handshake.");
			return Join::Busy;
		}
		active.guest_handshake = Some(GuestHandshake::new(
			id,
			name,
			permission,
			permissions,
			fingerprint,
			choices,
			keys,
		));
		guard.last_failures.remove(fingerprint);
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
		let Some(active) = guard.active() else {
			return false;
		};
		if guard.is_owner(fingerprint) {
			return active.microphone_busy(Some(crate::session::OWNER_MICROPHONE));
		}
		let microphone = active.guest_of(fingerprint).and_then(|link| link.microphone);
		active.microphone_busy(microphone)
	}

	/// The curtain over the start of the app, once its stream runs.
	pub(crate) async fn launch_curtain(
		&self,
	) -> Option<Arc<crate::session::stream::control::launch_curtain::LaunchCurtain>> {
		self.inner.lock().await.active().map(|active| active.launch_curtain())
	}

	/// The names of the server commands, in order.
	pub(crate) async fn server_commands(&self) -> Vec<String> {
		self.inner
			.lock()
			.await
			.settings
			.control
			.commands
			.iter()
			.map(|command| command.name.clone())
			.collect()
	}

	/// The running game's Quick Suspend for device `caller`: `Err` while the setting is off,
	/// `Ok(None)` without a running game.
	pub(crate) async fn quick_suspend(&self, caller: &str) -> Result<Option<SuspendHandle>, ()> {
		let guard = self.inner.lock().await;
		if !guard.settings.control.quick_suspend {
			return Err(());
		}
		let Some(active) = guard.active() else {
			return Ok(None);
		};
		Ok(Some(SuspendHandle {
			quick_suspend: active.quick_suspend(),
			owner: guard.is_owner(caller),
			guests: active.guests_streaming(),
			app_title: active.context().application.title.clone(),
			owner_device: guard.owner().map(str::to_string),
		}))
	}

	/// The night mode switch of the stream of device `caller`, while it streams the running game.
	pub(crate) async fn night_mode(&self, caller: &str) -> Option<Arc<crate::session::stream::audio::StreamAudio>> {
		use crate::session::stream::audio::OWNER_SLOT;
		let guard = self.inner.lock().await;
		let active = guard.active()?;
		let slot = if guard.is_owner(caller) {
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
		let active = guard.active()?;
		if guard.is_owner(caller) {
			Some(true)
		} else {
			active.guest_of(caller).map(|_| false)
		}
	}

	/// The port of the video stream.
	pub(crate) async fn video_port(&self) -> u16 {
		self.inner.lock().await.settings.video.port
	}

	/// The video's FEC share in percent, and the largest video packet by configuration (0: any).
	pub(crate) async fn fec_share_and_packet_cap(&self) -> (u8, usize) {
		let guard = self.inner.lock().await;
		(
			guard.settings.video.fec_percentage,
			guard.settings.video.max_packet_size,
		)
	}

	/// The video of the owner's stream, while it runs.
	pub(crate) async fn owner_video(&self) -> Option<crate::session::stream::video::VideoStreamHandle> {
		self.inner.lock().await.active().map(|active| active.video())
	}

	/// What is wrong with the stream of `caller` now, by Stream Doctor's names, the most
	/// disruptive first.
	pub(crate) async fn stream_problems(&self, caller: &str) -> Vec<&'static str> {
		let guard = self.inner.lock().await;
		let Some(active) = guard.active() else {
			return Vec::new();
		};
		if guard.is_owner(caller) {
			active.problems(None)
		} else {
			active
				.guest_of(caller)
				.map_or_else(Vec::new, |guest| active.problems(Some(&guest)))
		}
	}

	/// The video FEC share of the streams, in percent.
	pub(crate) async fn fec_percentage(&self) -> u8 {
		self.inner.lock().await.settings.video.fec_percentage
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
		self.inner.lock().await.settings.video.dynamic_hdr
	}

	/// Whether the setting of Quick Suspend is on.
	pub(crate) async fn quick_suspend_on(&self) -> bool {
		self.inner.lock().await.settings.control.quick_suspend
	}

	pub(crate) async fn guest_join(&self) -> crate::session::stream::control::GuestJoin {
		self.inner.lock().await.settings.control.guest_join
	}

	/// End the places of the guests whose time ended.
	pub(crate) async fn expire_guests(&self) {
		self.inner.lock().await.expire_guests();
	}

	/// Why the host ended the stream of device `fingerprint`, if it did (`/serverinfo`).
	/// The running session's compositor, for its clipboard.
	pub(crate) async fn compositor(&self) -> Option<crate::session::compositor::input::CompositorInput> {
		self.inner.lock().await.active().map(|active| active.compositor())
	}

	/// The bitrate of `caller`'s stream: the owner's or a guest's. Without one, the owner's for
	/// `/serverinfo`, and none for `/bitrate` (`streaming`).
	pub(crate) async fn http_bitrate(
		&self,
		caller: Option<&str>,
		streaming: bool,
	) -> Option<crate::session::stream::video::http_bitrate::HttpBitrate> {
		let guard = self.inner.lock().await;
		let active = guard.active()?;
		let owner = caller.is_some_and(|caller| guard.is_owner(caller));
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
		let active = guard.active();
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
			guard.settings.control.guest_join,
			guard.settings.control.guest_permission,
			guard.is_owner(caller),
			places
				.iter()
				.find(|place| place.fingerprint == caller)
				.map(|place| place.id),
			guard.owner().map(name),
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
		if !guard.is_owner(caller) {
			return Err(ActionError::NotOwner);
		}
		guard.expire_guests();
		match action {
			Action::Approve {
				id,
				permission,
				seconds,
			} => {
				let permission = permission.unwrap_or(guard.settings.control.guest_permission);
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
				if let Some(active) = guard.active()
					&& let Some(link) = active.guest(id)
				{
					link.input.set_permissions(link.device_input & permission.input());
				}
			},
			Action::KeyboardMouse(id) => {
				let Some(active) = guard.active() else {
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
		let Some(session) = &mut guard.session else {
			tracing::warn!("No active streaming session to resume.");
			return Err(());
		};
		if session.stop.is_shutdown_triggered() {
			tracing::warn!("Session is shutting down; rejecting resume.");
			return Err(());
		}
		let Some(active) = session.active_mut() else {
			tracing::warn!("No active streaming session to resume.");
			return Err(());
		};
		// The owner's handshake follows; a guest's that did not end is given up.
		if let Some(guest) = active.guest_handshake.take() {
			tracing::info!("The owner resumes; guest {} does not join.", guest.name);
		}
		active.resume.stage(keys);
		Ok(())
	}
}

/// Spawn a watchdog task to monitor the session for unexpected shutdowns.
fn spawn_session_watchdog(
	inner: Arc<Mutex<SessionManagerInner>>,
	number: u64,
	stop: ShutdownManager<SessionShutdownReason>,
	shutdown: ShutdownManager<ShutdownReason>,
) -> tokio::task::JoinHandle<()> {
	// Hold the application's shutdown open until the session has fully stopped:
	// the process exits once it completes, and exiting while the session's
	// threads are still tearing down (the encoder's Vulkan device, the
	// compositor's GL renderer) crashes in NVIDIA's exit handlers.
	let delay = shutdown
		.delay_shutdown_token()
		.inspect_err(|e| tracing::warn!("Failed to delay shutdown for the session: {e:?}"))
		.ok();
	tokio::spawn(async move {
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

		// First end the session so that the application exits as soon as possible. Taking the
		// session aborts its watchdog, which is this task: detach it first, or the abort would
		// cancel the wait below.
		let session = {
			let mut guard = inner.lock().await;
			match guard.session(number) {
				Some(session) => {
					drop(session.watchdog.take());
					guard.take_session()
				},
				None => None,
			}
		};
		if let Some(session) = session {
			session.end(SessionShutdownReason::ManagerShutdown);
		}

		// Then wait for the session to shut down.
		let timeout = std::time::Duration::from_secs(SESSION_SHUTDOWN_TIMEOUT_SECS);
		if tokio::time::timeout(timeout, stop.wait_shutdown_complete())
			.await
			.is_err()
		{
			tracing::error!("Session shutdown timed out after {SESSION_SHUTDOWN_TIMEOUT_SECS}s.");
		}
		drop(delay);
	})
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
