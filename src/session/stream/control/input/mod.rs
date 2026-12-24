use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use ferriscope::{InputEvent as SeatEvent, PenEvent, PenTool, pen_tilt};
use strum_macros::FromRepr;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::watch;

use self::gamepad::ControllerIdentity;
use self::gamepad::Gamepad;
use self::gamepad::GamepadConfig;
use self::pad_sound::{PadSoundConfig, PadSoundMessage};
use self::pointer::{Claim, PointerShare};
use self::remap::{HoldToHome, HoldTransition};
use self::touch::{Pen, PenToolKind, PointerEventKind, Touch};
use crate::session::compositor::input::{CompositorInput, scroll};
use crate::session::manager::SessionShutdownReason;

use self::{
	gamepad::{GamepadBattery, GamepadInfo, GamepadMotion, GamepadTouch, GamepadUpdate},
	keyboard::Key,
	mouse::{MouseButton, MouseMoveAbsolute, MouseMoveRelative, MouseScrollHorizontal, MouseScrollVertical},
};

use crate::clients::Permissions;
use crate::session::stream::control::FeedbackCommand;

pub(crate) mod gamepad;
mod keyboard;
mod mouse;
pub(crate) mod pad_sound;
pub(crate) mod pointer;
mod remap;
mod touch;
pub(crate) mod virtual_pad;

#[derive(FromRepr)]
#[repr(u32)]
enum InputEventType {
	KeyDown = 0x00000003,
	KeyUp = 0x00000004,
	MouseMoveAbsolute = 0x00000005,
	MouseMoveRelative = 0x00000007,
	MouseButtonDown = 0x00000008,
	MouseButtonUp = 0x00000009,
	MouseScrollVertical = 0x0000000A,
	MouseScrollHorizontal = 0x55000001,
	Touch = 0x55000002,
	Pen = 0x55000003,
	PenBarrelRoll = touch::PEN_BARREL_ROLL_MAGIC,
	GamepadInfo = 0x55000004, // Called ControllerArrival in Moonlight.
	GamepadTouch = 0x55000005,
	GamepadMotion = 0x55000006,
	GamepadBattery = 0x55000007,
	GamepadUpdate = 0x0000000C,
	GamepadEnableHaptics = 0x0000000D,
	Utf8Text = 0x00000017,
	/// Which physical controller a gamepad is: its USB vendor and product ID, sent just before
	/// its arrival.
	ControllerIdentity = 0x55000080,
}

#[derive(Debug)]
#[repr(u32)]
enum InputEvent {
	KeyDown(Key),
	KeyUp(Key),
	MouseMoveAbsolute(MouseMoveAbsolute),
	MouseMoveRelative(MouseMoveRelative),
	MouseButtonDown(MouseButton),
	MouseButtonUp(MouseButton),
	MouseScrollVertical(MouseScrollVertical),
	MouseScrollHorizontal(MouseScrollHorizontal),
	Touch(Touch),
	Pen(Pen),
	GamepadInfo(GamepadInfo),
	GamepadTouch(GamepadTouch),
	GamepadMotion(GamepadMotion),
	GamepadBattery(GamepadBattery),
	GamepadUpdate(GamepadUpdate),
	GamepadEnableHaptics,
	Utf8Text(String),
	ControllerIdentity(ControllerIdentity),
	PadSound(PadSoundMessage),
}

impl InputEvent {
	/// The permission ([`Permissions`] bit) a device needs to send this input.
	fn permission(&self) -> u32 {
		match self {
			Self::KeyDown(_) | Self::KeyUp(_) | Self::Utf8Text(_) => Permissions::KEYBOARD,
			Self::MouseMoveAbsolute(_)
			| Self::MouseMoveRelative(_)
			| Self::MouseButtonDown(_)
			| Self::MouseButtonUp(_)
			| Self::MouseScrollVertical(_)
			| Self::MouseScrollHorizontal(_) => Permissions::MOUSE,
			Self::Touch(_) => Permissions::TOUCH,
			Self::Pen(_) => Permissions::PEN,
			_ => Permissions::CONTROLLER,
		}
	}

	fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		if buffer.len() < 4 {
			tracing::warn!(
				"Expected control message to have at least 4 bytes, got {}",
				buffer.len()
			);
			return Err(());
		}

		let event_type = u32::from_le_bytes(buffer[..4].try_into().unwrap());
		match InputEventType::from_repr(event_type) {
			Some(InputEventType::KeyDown) => Ok(InputEvent::KeyDown(Key::from_bytes(&buffer[4..])?)),
			Some(InputEventType::KeyUp) => Ok(InputEvent::KeyUp(Key::from_bytes(&buffer[4..])?)),
			Some(InputEventType::MouseMoveAbsolute) => Ok(InputEvent::MouseMoveAbsolute(
				MouseMoveAbsolute::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseMoveRelative) => Ok(InputEvent::MouseMoveRelative(
				MouseMoveRelative::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseButtonDown) => {
				Ok(InputEvent::MouseButtonDown(MouseButton::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::MouseButtonUp) => {
				Ok(InputEvent::MouseButtonUp(MouseButton::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::MouseScrollVertical) => Ok(InputEvent::MouseScrollVertical(
				MouseScrollVertical::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseScrollHorizontal) => Ok(InputEvent::MouseScrollHorizontal(
				MouseScrollHorizontal::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::Touch) => Ok(InputEvent::Touch(Touch::from_bytes(&buffer[4..])?)),
			Some(InputEventType::Pen) => Ok(InputEvent::Pen(Pen::from_bytes(&buffer[4..])?)),
			Some(InputEventType::PenBarrelRoll) => Ok(InputEvent::Pen(Pen::with_barrel_roll(&buffer[4..])?)),
			Some(InputEventType::GamepadInfo) => Ok(InputEvent::GamepadInfo(GamepadInfo::from_bytes(&buffer[4..])?)),
			Some(InputEventType::GamepadTouch) => Ok(InputEvent::GamepadTouch(GamepadTouch::from_bytes(&buffer[4..])?)),
			Some(InputEventType::GamepadMotion) => {
				Ok(InputEvent::GamepadMotion(GamepadMotion::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadBattery) => {
				Ok(InputEvent::GamepadBattery(GamepadBattery::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadUpdate) => {
				Ok(InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadEnableHaptics) => Ok(InputEvent::GamepadEnableHaptics),
			Some(InputEventType::ControllerIdentity) => Ok(InputEvent::ControllerIdentity(
				ControllerIdentity::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::Utf8Text) => {
				let text = String::from_utf8(buffer[4..].to_vec())
					.map_err(|e| tracing::warn!("Invalid UTF-8 in text event: {e}"))?;
				if text.is_empty() {
					tracing::warn!("Received empty text event");
					return Err(());
				}
				Ok(InputEvent::Utf8Text(text))
			},
			None => {
				tracing::warn!("Received unknown event type: {event_type}");
				Err(())
			},
		}
	}
}

pub(crate) struct InputHandler {
	compositor: CompositorInput,
	gamepad_tx: mpsc::Sender<(InputEvent, mpsc::Sender<FeedbackCommand>)>,
	/// The inputs the session's device may send ([`Permissions`] bits).
	permissions: Arc<AtomicU32>,
	gamepad_config: GamepadConfig,
	device_tag: String,
	/// The session's one pointer, which the owner and the guests share.
	pointer: PointerShare,
	/// Whose input this handles.
	client: Client,
	/// The keys a guest holds, which go when it leaves.
	keys_down: std::sync::Mutex<Vec<u32>>,
	trouble: Arc<Trouble>,
	/// How many times the client connected, for its pads.
	connection: Arc<AtomicU32>,
}

/// What goes wrong with a client's input, for the Stream Doctor.
#[derive(Default)]
struct Trouble {
	/// The kernel made no pad for the client's last controller.
	no_pad: AtomicBool,
	/// When the client last sent input that it may not send.
	refused: std::sync::Mutex<Option<Instant>>,
}

/// How long refused input is a problem after the last of it.
const REFUSED_FOR: Duration = Duration::from_secs(10);

/// Whose input an [`InputHandler`] handles.
#[derive(Clone, Copy, Debug)]
enum Client {
	Owner,
	/// A guest, with its number in the pointer share and the size of its stream, which shows the
	/// output between black bars where the shapes differ.
	Guest {
		id: u32,
		stream: (u32, u32),
		/// The owner's device's second screen: its pointer goes to the compositor's second
		/// output, and it does not share the pointer with the owner, whose device it is.
		second_screen: bool,
	},
}

impl Client {
	fn id(self) -> u32 {
		match self {
			Self::Owner => pointer::OWNER,
			Self::Guest { id, .. } => id,
		}
	}

	/// The first number of the client's pads among the session's pads: the owner's pads keep
	/// their own index, and each guest gets 16 numbers of its own.
	fn pad_base(self) -> u8 {
		match self {
			Self::Owner => 0,
			Self::Guest { id, .. } => ((id - 1) % 15 + 1) as u8 * 16,
		}
	}
}

/// The inputs a guest never sends: its touch and pen would fight the owner's.
const GUEST_NEVER: u32 = Permissions::TOUCH | Permissions::PEN;

impl InputHandler {
	pub fn new(
		compositor: CompositorInput,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: String,
		permissions: Arc<AtomicU32>,
		prepared: Vec<crate::extensions::PreparedController>,
	) -> Result<Self, ()> {
		Self::start(
			compositor,
			stop_session_manager,
			gamepad_config,
			device_tag,
			permissions,
			Client::Owner,
			PointerShare::default(),
			prepared,
		)
	}

	/// An input handler for `client`, with its own gamepad thread, which makes the pads of the
	/// `prepared` controllers at once.
	#[allow(clippy::too_many_arguments)]
	fn start(
		compositor: CompositorInput,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: String,
		permissions: Arc<AtomicU32>,
		client: Client,
		pointer: PointerShare,
		prepared: Vec<crate::extensions::PreparedController>,
	) -> Result<Self, ()> {
		let (gamepad_tx, gamepad_rx) = mpsc::channel(10);
		let pad_base = client.pad_base();
		let (thread_config, thread_tag) = (gamepad_config.clone(), device_tag.clone());
		let trouble = Arc::new(Trouble::default());
		let thread_trouble = trouble.clone();
		let connection = Arc::new(AtomicU32::new(0));
		let thread_connection = connection.clone();

		std::thread::spawn(move || {
			let rt = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("Failed to create tokio runtime for input handler");

			rt.block_on(async move {
				let local = tokio::task::LocalSet::new();
				local
					.run_until(async move {
						run_gamepad_handler(
							gamepad_rx,
							stop_session_manager,
							thread_config,
							thread_tag,
							pad_base,
							prepared,
							thread_trouble,
							thread_connection,
						)
						.await;
					})
					.await;
			});
		});

		Ok(Self {
			compositor,
			gamepad_tx,
			permissions,
			gamepad_config,
			device_tag,
			pointer,
			client,
			keys_down: std::sync::Mutex::new(Vec::new()),
			trouble,
			connection,
		})
	}

	/// The input handler of a guest beside the owner of `self`: the same compositor and pointer,
	/// and its own gamepads, which come after the owner's as the next players and stop with
	/// `stop`. `id` is the guest's number in the guest list. `permissions` are the inputs the
	/// guest may send, without touch and pen. Its stream is `stream` in size.
	pub fn guest(
		&self,
		id: u32,
		stop: ShutdownManager<SessionShutdownReason>,
		permissions: Arc<AtomicU32>,
		stream: (u32, u32),
		gamepad: Option<virtual_pad::ProfileKind>,
		second_screen: bool,
	) -> Result<Self, ()> {
		Self::start(
			self.compositor.clone(),
			stop,
			GamepadConfig {
				profile_override: gamepad,
				// The microphone in the session is the owner's.
				sound: (self.gamepad_config.sound.clone()).map(|sound| PadSoundConfig {
					microphone: false,
					..sound
				}),
				..self.gamepad_config.clone()
			},
			self.device_tag.clone(),
			permissions,
			Client::Guest {
				id,
				stream,
				second_screen,
			},
			self.pointer.clone(),
			Vec::new(),
		)
	}

	/// The guest leaves: the owner holds the pointer again, and the guest's buttons and keys go.
	pub fn leave(&self) {
		let buttons = self.pointer.leave(self.client.id());
		let keys = std::mem::take(&mut *self.keys_down());
		if !buttons.is_empty() || !keys.is_empty() {
			tracing::debug!(
				"Guest {} lets go of buttons {buttons:?} and keys {keys:?}.",
				self.client.id()
			);
		}
		for code in buttons {
			self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
		}
		for code in keys {
			self.compositor.send(SeatEvent::Key { code, pressed: false });
		}
	}

	/// Change the inputs a guest may send. A guest that may no longer use the keyboard or the
	/// mouse lets go of what it holds, as if it left.
	pub fn set_permissions(&self, permissions: u32) {
		let before = self.permissions.swap(permissions, Ordering::Relaxed);
		let taken = before & !permissions;
		if taken & (Permissions::KEYBOARD | Permissions::MOUSE) != 0 {
			self.leave();
		}
	}

	/// Give the session's pointer to client `client` (a guest's number, or the owner's), and let
	/// go of the buttons of the client that held it.
	pub fn give_pointer(&self, client: u32) {
		for code in self.pointer.give(client, Instant::now()) {
			self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
		}
	}

	/// The client connected, for the first time or again: its pads let go of what its last
	/// connection held.
	pub fn connected(&self) {
		self.connection.fetch_add(1, Ordering::Relaxed);
	}

	/// The kernel made no pad for the client's last controller.
	pub fn pads_fail(&self) -> bool {
		self.trouble.no_pad.load(Ordering::Relaxed)
	}

	/// The client sends input now that its permissions do not allow.
	pub fn input_refused(&self) -> bool {
		self.refused().is_some_and(|at| at.elapsed() < REFUSED_FOR)
	}

	fn refused(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
		self.trouble
			.refused
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// The client that holds the session's pointer: a guest's number, or the owner's.
	pub fn pointer_holder(&self) -> u32 {
		self.pointer.holder()
	}

	/// The keys a guest pressed and did not let go yet. Empty for the owner.
	fn keys_down(&self) -> std::sync::MutexGuard<'_, Vec<u32>> {
		self.keys_down.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Note a guest's key press or release, for [`Self::leave`].
	fn note_key(&self, code: u32, pressed: bool) {
		if matches!(self.client, Client::Owner) {
			return;
		}
		let mut keys = self.keys_down();
		keys.retain(|&down| down != code);
		if pressed {
			keys.push(code);
		}
	}

	/// Whether this client may use the pointer now; it then holds it.
	fn claim_pointer(&self) -> bool {
		match self.pointer.claim(self.client.id(), Instant::now()) {
			Claim::Granted { release } => {
				for code in release {
					self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
				}
				true
			},
			Claim::Refused => false,
		}
	}

	async fn handle_input(&self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let needed = event.permission();
		let mut allowed = self.permissions.load(Ordering::Relaxed);
		if matches!(self.client, Client::Guest { .. }) {
			allowed &= !GUEST_NEVER;
		}
		if allowed & needed == 0 {
			tracing::trace!("Dropping input the device may not send: {event:?}");
			*self.refused() = Some(Instant::now());
			return Ok(());
		}
		let second_screen = matches!(
			self.client,
			Client::Guest {
				second_screen: true,
				..
			}
		);
		if needed == Permissions::MOUSE && !second_screen && !self.claim_pointer() {
			tracing::trace!("Dropping pointer input: another client holds the pointer.");
			return Ok(());
		}
		match event {
			InputEvent::KeyDown(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Pressing key: {key:?} (keycode: {code})");
					self.note_key(code, true);
					self.compositor.send(SeatEvent::Key { code, pressed: true });
				}
			},
			InputEvent::KeyUp(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Releasing key: {key:?} (keycode: {code})");
					self.note_key(code, false);
					self.compositor.send(SeatEvent::Key { code, pressed: false });
				}
			},
			InputEvent::MouseMoveAbsolute(event) => {
				tracing::trace!("Absolute mouse movement: {event:?}");
				let motion = match self.client {
					Client::Owner => {
						self.compositor
							.pointer_motion(event.x, event.y, event.screen_width, event.screen_height)
					},
					Client::Guest {
						stream,
						second_screen: true,
						..
					} => {
						let (x, y) = second_screen_point(
							(f64::from(event.x), f64::from(event.y)),
							(f64::from(event.screen_width), f64::from(event.screen_height)),
							stream,
						);
						SeatEvent::SecondScreenPointerMotion { x, y }
					},
					Client::Guest { stream, .. } => {
						let (x, y) = pointer::guest_point(
							(f64::from(event.x), f64::from(event.y)),
							(f64::from(event.screen_width), f64::from(event.screen_height)),
							stream,
							self.compositor.size(),
						);
						SeatEvent::PointerMotion { x, y }
					},
				};
				self.compositor.send(motion);
			},
			InputEvent::MouseMoveRelative(event) => {
				tracing::trace!("Moving mouse relative: {event:?}");
				self.compositor.send(SeatEvent::PointerMotionDelta {
					dx: f64::from(event.x),
					dy: f64::from(event.y),
				});
			},
			InputEvent::MouseButtonDown(button) => {
				tracing::trace!("Pressing mouse button: {button:?}");
				let code: u32 = button.into();
				self.pointer.button(self.client.id(), code, true);
				self.compositor.send(SeatEvent::PointerButton { code, pressed: true });
			},
			InputEvent::MouseButtonUp(button) => {
				tracing::trace!("Releasing mouse button: {button:?}");
				let code: u32 = button.into();
				self.pointer.button(self.client.id(), code, false);
				self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
			},
			InputEvent::MouseScrollVertical(event) => {
				tracing::trace!("Scrolling vertically: {event:?}");
				self.compositor.send(scroll(event.amount, false));
			},
			InputEvent::MouseScrollHorizontal(event) => {
				tracing::trace!("Scrolling horizontally: {event:?}");
				self.compositor.send(scroll(event.amount, true));
			},
			InputEvent::Touch(event)
				if let Client::Guest {
					stream,
					second_screen: true,
					..
				} = self.client =>
			{
				// The second output takes no touch: the first finger is the pointer there.
				if event.pointer_id != 0 {
					return Ok(());
				}
				let (x, y) = (
					f64::from(event.x.clamp(0.0, 1.0)) * f64::from(stream.0),
					f64::from(event.y.clamp(0.0, 1.0)) * f64::from(stream.1),
				);
				let motion = SeatEvent::SecondScreenPointerMotion { x, y };
				let left = u32::from(MouseButton::Left);
				match event.event_kind {
					PointerEventKind::Down => {
						self.compositor.send(motion);
						self.compositor.send(SeatEvent::PointerButton {
							code: left,
							pressed: true,
						});
					},
					PointerEventKind::Move => self.compositor.send(motion),
					PointerEventKind::Up | PointerEventKind::Cancel | PointerEventKind::CancelAll => {
						self.compositor.send(SeatEvent::PointerButton {
							code: left,
							pressed: false,
						});
					},
					PointerEventKind::Hover | PointerEventKind::ButtonOnly | PointerEventKind::HoverLeave => {},
				}
			},
			InputEvent::Touch(event) => {
				tracing::trace!("Touch input: {event:?}");
				let slot = event.pointer_id;
				let (x, y) = self.compositor.touch_point(event.x, event.y);
				let seat_event = match event.event_kind {
					PointerEventKind::Down => Some(SeatEvent::TouchDown { slot, x, y }),
					PointerEventKind::Move => Some(SeatEvent::TouchMotion { slot, x, y }),
					PointerEventKind::Up | PointerEventKind::Cancel => Some(SeatEvent::TouchUp { slot }),
					PointerEventKind::CancelAll => Some(SeatEvent::TouchCancel),
					PointerEventKind::Hover | PointerEventKind::ButtonOnly | PointerEventKind::HoverLeave => None,
				};
				if let Some(seat_event) = seat_event {
					self.compositor.send_touch(seat_event);
				}
			},
			InputEvent::Pen(event) => {
				tracing::trace!("Pen input: {event:?}");
				self.compositor.send(pen_event(&self.compositor, &event));
			},
			InputEvent::Utf8Text(text) => {
				tracing::trace!("Typing clipboard text.");
				self.compositor.send(SeatEvent::Text(text));
			},
			// Gamepad events: forward to gamepad handler thread. A guest's wait for no one: its
			// events are dropped while its handler is busy (making a pad takes a moment), so the
			// control stream, which the owner's messages share, never waits for it.
			gamepad_event => match self.client {
				Client::Owner => {
					self.gamepad_tx
						.send((gamepad_event, feedback))
						.await
						.map_err(|e| tracing::warn!("Failed to send gamepad event: {e}"))?;
				},
				Client::Guest { id, .. } => {
					if let Err(e) = self.gamepad_tx.try_send((gamepad_event, feedback)) {
						tracing::debug!("Dropping a gamepad event of guest {id}: {e}");
					}
				},
			},
		}
		Ok(())
	}

	/// What the session's device may do ([`Permissions`] bits).
	pub fn permissions(&self) -> Arc<AtomicU32> {
		self.permissions.clone()
	}

	/// The compositor that input goes to.
	pub fn compositor(&self) -> &CompositorInput {
		&self.compositor
	}

	/// The tag of the session's devices.
	pub fn device_tag(&self) -> &str {
		&self.device_tag
	}

	/// Whether the client has every input permission.
	pub fn may_send_all_input(&self) -> bool {
		self.permissions.load(Ordering::Relaxed) & Permissions::INPUT == Permissions::INPUT
	}

	/// Handle a client's message about the sound of its pads.
	pub async fn handle_pad_sound(&self, kind: u16, body: &[u8], feedback: mpsc::Sender<FeedbackCommand>) {
		match PadSoundMessage::parse(kind, body) {
			Some(message) => {
				let _ = self.handle_input(InputEvent::PadSound(message), feedback).await;
			},
			None => tracing::debug!("Dropping a malformed message about a pad's sound ({kind:#06x})."),
		}
	}

	pub async fn handle_raw_input(&self, event: &[u8], feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let event = InputEvent::from_bytes(event)?;
		self.handle_input(event, feedback).await
	}
}

/// Per-gamepad slot holding the virtual pad, remap state, and rumble tracking.
struct GamepadSlot {
	/// The virtual pad.
	gamepad: Gamepad,

	/// Hold-to-Home button remap state machine.
	remap: HoldToHome,

	/// Channel to send feedback commands (rumble, LED, trigger effects, motion)
	/// back to the client.
	feedback_tx: mpsc::Sender<FeedbackCommand>,

	/// Gamepad index assigned by the client (0-15).
	index: u8,

	/// Wakes the timer task when a new hold-to-Home deadline is set.
	timer_wake: Arc<Notify>,

	/// Rumble intensity for the hold-to-Home activation pulse (0.0-1.0).
	home_rumble_intensity: f64,

	/// Duration of the hold-to-Home activation rumble pulse.
	home_rumble_duration: Duration,

	/// Instant at which the hold-to-Home rumble pulse should be turned off,
	/// or `None` if no pulse is active.
	home_rumble_off_at: Option<Instant>,

	/// A pad made at launch for a prepared controller, until the client's controller takes it.
	prepared: Option<PreparedPad>,

	/// The number of the client's connection that used the pad last.
	connection: u32,
}

/// A pad made before its controller arrived: its feedback waits for the client.
struct PreparedPad {
	/// The pad's kind; an arrival that asks for another kind gets a new pad.
	profile: virtual_pad::ProfileKind,
	/// Where the pad's feedback goes once the controller arrives.
	client: watch::Sender<Option<mpsc::Sender<FeedbackCommand>>>,
}

impl PreparedPad {
	/// A relay for the feedback of a pad whose client is not there yet: it keeps the requests for
	/// motion events and drops the rest (rumble for nobody), and passes everything on once the
	/// client is there.
	fn relay(profile: virtual_pad::ProfileKind) -> (Self, mpsc::Sender<FeedbackCommand>) {
		let (feedback_tx, mut feedback_rx) = mpsc::channel::<FeedbackCommand>(64);
		let (client, mut client_rx) = watch::channel::<Option<mpsc::Sender<FeedbackCommand>>>(None);
		tokio::task::spawn_local(async move {
			let mut waiting = Vec::new();
			loop {
				tokio::select! {
					command = feedback_rx.recv() => {
						let Some(command) = command else { return };
						let target = client_rx.borrow().clone();
						match target {
							Some(target) => {
								let _ = target.send(command).await;
							},
							None => {
								if matches!(command, FeedbackCommand::EnableMotionEvent(_)) {
									waiting.push(command);
								}
							},
						}
					},
					changed = client_rx.changed() => {
						if changed.is_err() {
							// The pad was given to its controller or dropped; pass on what is left.
							let target = client_rx.borrow().clone();
							if let Some(target) = target {
								for command in waiting.drain(..) {
									let _ = target.send(command).await;
								}
								while let Some(command) = feedback_rx.recv().await {
									let _ = target.send(command).await;
								}
							}
							return;
						}
						let target = client_rx.borrow_and_update().clone();
						if let Some(target) = target {
							for command in waiting.drain(..) {
								let _ = target.send(command).await;
							}
						}
					},
				}
			}
		});
		(Self { profile, client }, feedback_tx)
	}
}

impl GamepadSlot {
	async fn new(
		info: &GamepadInfo,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
		device_tag: &str,
		pad_base: u8,
		connection: u32,
	) -> Result<Self, ()> {
		let gamepad = Gamepad::new(
			info,
			pad_base.wrapping_add(info.index),
			feedback_tx.clone(),
			device_tag,
			config,
		)
		.await?;
		Ok(Self {
			gamepad,
			remap: HoldToHome::new(config),
			feedback_tx,
			index: info.index,
			timer_wake,
			home_rumble_intensity: config.home_button.rumble_intensity,
			home_rumble_duration: Duration::from_millis(config.home_button.rumble_duration_ms),
			home_rumble_off_at: None,
			prepared: None,
			connection,
		})
	}

	/// Give a prepared pad to its client: its feedback goes to `feedback_tx` from now on.
	fn take(&mut self, feedback_tx: &mpsc::Sender<FeedbackCommand>) {
		if let Some(prepared) = self.prepared.take() {
			tracing::info!(
				index = self.index,
				"The client's controller takes the pad prepared at launch."
			);
			prepared.client.send_replace(Some(feedback_tx.clone()));
		}
	}

	/// The client uses this pad in its connection number `connection`: let go of what an earlier
	/// one held. A client can also announce a pad again in the same connection, which changes nothing.
	fn follow(&mut self, connection: u32) {
		if self.connection != connection {
			self.connection = connection;
			self.remap.reconnect();
			self.gamepad.set_pressed(0);
		}
	}

	/// Apply button flags through the remap layer. Returns any transition.
	fn apply_buttons(&mut self, update: &GamepadUpdate, now: Instant) -> HoldTransition {
		let (remapped, transition) = self.remap.apply(update.button_flags(), update.axes_moved(), now);
		self.gamepad.set_pressed(remapped);
		self.check_rumble(now);
		// Wake the timer task so it can pick up any new deadline.
		self.timer_wake.notify_one();
		self.maybe_fire_rumble(transition, now)
	}

	/// Advance the remap state machine using internally tracked button state.
	fn advance(&mut self, now: Instant) -> HoldTransition {
		self.check_rumble(now);
		let (remapped, transition) = self.remap.advance(now);
		self.gamepad.set_pressed(remapped);
		self.maybe_fire_rumble(transition, now)
	}

	/// The next time at which `advance()` should be called, or `None`.
	/// Includes both remap deadlines and the rumble turn-off deadline.
	fn next_deadline(&self) -> Option<Instant> {
		let remap = self.remap.next_deadline();
		let rumble = self.home_rumble_off_at;
		match (remap, rumble) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(Some(a), None) => Some(a),
			(None, Some(b)) => Some(b),
			(None, None) => None,
		}
	}

	fn check_rumble(&mut self, now: Instant) {
		if let Some(off_at) = self.home_rumble_off_at
			&& now >= off_at
		{
			self.send_rumble(0, 0);
			self.home_rumble_off_at = None;
		}
	}

	fn maybe_fire_rumble(&mut self, transition: HoldTransition, now: Instant) -> HoldTransition {
		if transition == HoldTransition::HomeActivated
			&& self.home_rumble_off_at.is_none()
			&& self.home_rumble_intensity > 0.0
			&& !self.home_rumble_duration.is_zero()
		{
			let intensity = (self.home_rumble_intensity * u16::MAX as f64) as u16;
			self.send_rumble(intensity, intensity);
			self.home_rumble_off_at = Some(now + self.home_rumble_duration);
		}
		transition
	}

	fn send_rumble(&self, low_frequency: u16, high_frequency: u16) {
		let _ = self.feedback_tx.try_send(FeedbackCommand::Rumble(
			crate::session::stream::control::feedback::RumbleCommand {
				id: self.index as u16,
				low_frequency,
				high_frequency,
			},
		));
	}
}

#[allow(clippy::too_many_arguments)]
async fn run_gamepad_handler(
	mut command_rx: mpsc::Receiver<(InputEvent, mpsc::Sender<FeedbackCommand>)>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	gamepad_config: GamepadConfig,
	device_tag: String,
	pad_base: u8,
	prepared: Vec<crate::extensions::PreparedController>,
	trouble: Arc<Trouble>,
	connection: Arc<AtomicU32>,
) {
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::InputHandlerStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	let gamepads = Arc::new(Mutex::new([const { None }; 16]));
	// The identity a client sent for each controller, for its next arrival.
	let mut identities: [Option<ControllerIdentity>; 16] = [None; 16];
	let timer_wake = Arc::new(Notify::new());

	// Spawn a timer task that advances gamepads with pending deadlines.
	let gamepads_timer = gamepads.clone();
	let timer_wake_for_timer = timer_wake.clone();
	tokio::task::spawn_local(run_timer_task(gamepads_timer, timer_wake_for_timer));

	// The client's controllers get their pads now, before the game looks for them.
	for controller in &prepared {
		let Some(info) = GamepadInfo::prepared(controller) else {
			tracing::debug!("Not preparing a controller of an unknown kind: {controller:?}");
			continue;
		};
		let (relay, feedback_tx) = PreparedPad::relay(gamepad_config.profile_for(&info));
		if let Ok(mut slot) = GamepadSlot::new(
			&info,
			feedback_tx,
			&gamepad_config,
			timer_wake.clone(),
			&device_tag,
			pad_base,
			connection.load(Ordering::Relaxed),
		)
		.await
		{
			tracing::info!(index = info.index, "Prepared a pad for a controller of the launch.");
			slot.prepared = Some(relay);
			gamepads.lock().await[usize::from(info.index)] = Some(slot);
		}
	}

	while let Ok(Some((command, feedback_tx))) = stop_session_manager.wrap_cancel(command_rx.recv()).await {
		match command {
			InputEvent::ControllerIdentity(identity) => {
				tracing::debug!("Controller identity: {identity:?}");
				if let Some(slot) = identities.get_mut(usize::from(identity.index)) {
					*slot = Some(identity);
				}
			},
			InputEvent::GamepadInfo(mut gamepad) => {
				gamepad.identity = identities.get(usize::from(gamepad.index)).copied().flatten();
				tracing::debug!("Gamepad info: {gamepad:?}");
				let idx = gamepad.index as usize;
				if idx >= 16 {
					tracing::warn!(
						"Received info for gamepad {}, but we only have 16 slots.",
						gamepad.index
					);
					continue;
				}

				let needs_create = {
					let mut gamepads = gamepads.lock().await;
					// A pad prepared at launch: the controller takes it when it is the kind it
					// asks for, and gets a new one otherwise.
					let profile = gamepad_config.profile_for(&gamepad);
					if let Some(slot) = gamepads[idx].as_mut()
						&& let Some(prepared) = slot.prepared.as_ref()
					{
						if prepared.profile == profile {
							slot.take(&feedback_tx);
						} else {
							tracing::info!(
								index = idx,
								"The controller is not the kind prepared at launch; replacing its pad."
							);
							gamepads[idx] = None;
						}
					}
					if let Some(slot) = gamepads[idx].as_mut() {
						slot.gamepad.set_capabilities(&gamepad);
						slot.follow(connection.load(Ordering::Relaxed));
					}
					gamepads[idx].is_none()
				};

				if needs_create {
					let new_slot = GamepadSlot::new(
						&gamepad,
						feedback_tx,
						&gamepad_config,
						timer_wake.clone(),
						&device_tag,
						pad_base,
						connection.load(Ordering::Relaxed),
					)
					.await;
					trouble.no_pad.store(new_slot.is_err(), Ordering::Relaxed);
					if let Ok(new_slot) = new_slot {
						gamepads.lock().await[idx] = Some(new_slot);
					}
				}
			},
			InputEvent::PadSound(message) => {
				if let Some(slot) = gamepads.lock().await[usize::from(message.pad())].as_ref() {
					slot.gamepad.sound_message(&message);
				}
			},
			InputEvent::GamepadTouch(gamepad_touch) => {
				tracing::trace!("Gamepad touch: {gamepad_touch:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_touch.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received touch for gamepad {}, but we only have {} gamepads.",
						gamepad_touch.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_touch.index as usize].as_mut() {
					Some(slot) => slot.gamepad.touch(&gamepad_touch),
					None => tracing::warn!(
						"Received touch for gamepad {}, but no gamepad is connected.",
						gamepad_touch.index
					),
				}
			},
			InputEvent::GamepadMotion(gamepad_motion) => {
				tracing::trace!("Gamepad motion: {gamepad_motion:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_motion.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received motion for gamepad {}, but we only have {} gamepads.",
						gamepad_motion.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_motion.index as usize].as_mut() {
					Some(slot) => slot.gamepad.set_motion(&gamepad_motion),
					None => tracing::warn!(
						"Received motion for gamepad {}, but no gamepad is connected.",
						gamepad_motion.index
					),
				}
			},
			InputEvent::GamepadBattery(gamepad_battery) => {
				tracing::trace!("Gamepad battery: {gamepad_battery:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_battery.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received battery for gamepad {}, but we only have {} gamepads.",
						gamepad_battery.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_battery.index as usize].as_mut() {
					Some(slot) => slot.gamepad.set_battery(&gamepad_battery),
					None => tracing::warn!(
						"Received battery for gamepad {}, but no gamepad is connected.",
						gamepad_battery.index
					),
				}
			},
			InputEvent::GamepadUpdate(gamepad_update) => {
				tracing::trace!("Gamepad update: {gamepad_update:?}");
				let idx = gamepad_update.index as usize;
				if idx >= 16 {
					tracing::warn!(
						"Received update for gamepad {}, but we only have 16 gamepads.",
						gamepad_update.index
					);
					continue;
				}

				// Some clients (e.g. Moonlight Android OSC) send GamepadUpdate without a
				// preceding GamepadInfo. Auto-create a default gamepad in that case.
				let needs_create = {
					let gamepads = gamepads.lock().await;
					gamepads[idx].is_none() && gamepad_update.active_gamepad_mask & (1 << gamepad_update.index) != 0
				};

				if needs_create {
					tracing::info!(
						"Received update for gamepad {} before its arrival, creating a default gamepad.",
						gamepad_update.index
					);
					let synthetic_info = GamepadInfo::default_for_index(gamepad_update.index as u8);
					if let Ok(new_slot) = GamepadSlot::new(
						&synthetic_info,
						feedback_tx.clone(),
						&gamepad_config,
						timer_wake.clone(),
						&device_tag,
						pad_base,
						connection.load(Ordering::Relaxed),
					)
					.await
					{
						let mut gamepads = gamepads.lock().await;
						gamepads[idx] = Some(new_slot);
					}
				}

				let mut gamepads = gamepads.lock().await;
				match gamepads[idx].as_mut() {
					Some(slot) => {
						// A prepared pad used before its arrival is the client's all the same.
						slot.take(&feedback_tx);
						slot.follow(connection.load(Ordering::Relaxed));
						let now = Instant::now();
						slot.apply_buttons(&gamepad_update, now);
						slot.gamepad.apply_update(&gamepad_update);
					},
					None => tracing::warn!(
						"Received update for gamepad {}, but no gamepad is connected.",
						gamepad_update.index
					),
				}

				// Disconnect gamepads that are no longer active. The remap state is
				// owned by the GamepadSlot, so dropping it resets the hold-to-Home state.
				for (i, slot) in gamepads.iter_mut().enumerate() {
					if slot.is_some() && gamepad_update.active_gamepad_mask & (1 << i) == 0 {
						tracing::debug!("Gamepad {} disconnected.", i);
						*slot = None;
					}
				}
			},
			InputEvent::GamepadEnableHaptics => {
				tracing::debug!("Received request to enable haptics on gamepads.");
				// We don't actually need to do anything.
			},
			_ => {
				tracing::warn!("Gamepad handler received unexpected non-gamepad event.");
			},
		}
	}

	tracing::debug!("Input handler stopped.");
}

async fn run_timer_task(gamepads: Arc<Mutex<[Option<GamepadSlot>; 16]>>, wake: Arc<Notify>) {
	loop {
		// Find the soonest deadline across all gamepads.
		let next_deadline = {
			let gamepads = gamepads.lock().await;
			gamepads
				.iter()
				.filter_map(|s| s.as_ref().and_then(|s| s.next_deadline()))
				.min()
		};

		let timer = async {
			match next_deadline {
				Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
				None => std::future::pending::<()>().await,
			}
		};

		tokio::select! {
			_ = timer => {},
			_ = wake.notified() => {},
		}

		// Advance any gamepad whose deadline has passed.
		let now = Instant::now();
		let mut gamepads = gamepads.lock().await;
		for slot in gamepads.iter_mut().flatten() {
			if slot.next_deadline().is_some_and(|d| now >= d) {
				slot.advance(now);
			}
		}
	}
}

/// Moonlight's "rotation unknown" value (`LI_ROT_UNKNOWN`).
const PEN_ROTATION_UNKNOWN: u16 = 0xFFFF;
/// Moonlight's "tilt unknown" value (`LI_TILT_UNKNOWN`).
const PEN_TILT_UNKNOWN: u8 = 0xFF;

/// A Moonlight pen event as the compositor seat's pen event.
///
/// Hover reports the distance and a touching pen (down, move) the pressure,
/// both in `0..=1`; a lifted pen (up) reports neither. Cancel and leaving
/// hover range end the pen's proximity.
fn pen_event(compositor: &CompositorInput, pen: &Pen) -> SeatEvent {
	let buttons = u32::from(pen.buttons);
	let kind = match pen.event_kind {
		PointerEventKind::Cancel | PointerEventKind::HoverLeave | PointerEventKind::CancelAll => {
			return SeatEvent::PenLeave;
		},
		PointerEventKind::ButtonOnly => return SeatEvent::PenButtons { buttons },
		kind @ (PointerEventKind::Hover | PointerEventKind::Down | PointerEventKind::Up | PointerEventKind::Move) => {
			kind
		},
	};
	let (x, y) = compositor.touch_point(pen.x, pen.y);
	let contact = matches!(kind, PointerEventKind::Down | PointerEventKind::Move);
	let value = f64::from(pen.pressure_or_distance);
	let tilt = (pen.rotation != PEN_ROTATION_UNKNOWN && pen.tilt != PEN_TILT_UNKNOWN)
		.then(|| pen_tilt(f64::from(pen.rotation), f64::from(pen.tilt)));
	SeatEvent::Pen(PenEvent {
		tool: match pen.tool_kind {
			PenToolKind::Eraser => PenTool::Eraser,
			PenToolKind::Pen | PenToolKind::Unknown => PenTool::Pen,
		},
		x,
		y,
		contact,
		pressure: contact.then_some(value),
		distance: (kind == PointerEventKind::Hover).then_some(value),
		tilt,
		rotation: pen.barrel_roll.map(f64::from),
		buttons,
	})
}

/// A point of a second screen's stream of `stream` size, which a client gives on a screen of
/// `screen` size: where it is on the second output, which has the stream's size.
fn second_screen_point(point: (f64, f64), screen: (f64, f64), stream: (u32, u32)) -> (f64, f64) {
	let scale = |value: f64, from: f64, to: u32| {
		if from <= 0.0 {
			return 0.0;
		}
		(value / from * f64::from(to)).clamp(0.0, f64::from(to.saturating_sub(1)))
	};
	(scale(point.0, screen.0, stream.0), scale(point.1, screen.1, stream.1))
}

#[cfg(test)]
mod tests {
	use super::InputEvent;

	#[test]
	fn a_second_screen_point_lands_on_the_second_output() {
		assert_eq!(
			super::second_screen_point((640.0, 360.0), (1280.0, 720.0), (1920, 1080)),
			(960.0, 540.0)
		);
		assert_eq!(
			super::second_screen_point((2000.0, -5.0), (1280.0, 720.0), (1920, 1080)),
			(1919.0, 0.0)
		);
		assert_eq!(
			super::second_screen_point((1.0, 1.0), (0.0, 0.0), (1920, 1080)),
			(0.0, 0.0)
		);
	}

	#[test]
	fn each_guest_numbers_its_pads_apart() {
		use super::Client;
		assert_eq!(Client::Owner.pad_base(), 0);
		let first = Client::Guest {
			id: 1,
			stream: (1, 1),
			second_screen: false,
		}
		.pad_base();
		let second = Client::Guest {
			id: 2,
			stream: (1, 1),
			second_screen: false,
		}
		.pad_base();
		assert_eq!((first, second), (16, 32));
		// The 16th guest of a session reuses the first one's numbers, never the owner's.
		assert_eq!(
			Client::Guest {
				id: 16,
				stream: (1, 1),
				second_screen: false
			}
			.pad_base(),
			16
		);
		assert_eq!(
			Client::Guest {
				id: 15,
				stream: (1, 1),
				second_screen: false
			}
			.pad_base(),
			240
		);
	}

	#[test]
	fn parses_utf8_text_event() {
		let payload = [0x17, 0x00, 0x00, 0x00, b'h', b'e', b'y'];
		assert!(matches!(
			InputEvent::from_bytes(&payload),
			Ok(InputEvent::Utf8Text(text)) if text == "hey"
		));
	}

	fn pen(event_kind: super::PointerEventKind, tool_kind: super::PenToolKind) -> super::Pen {
		super::Pen {
			event_kind,
			tool_kind,
			buttons: 0b10,
			x: 0.5,
			y: 0.25,
			pressure_or_distance: 0.75,
			rotation: 90,
			tilt: 30,
			barrel_roll: Some(45),
		}
	}

	#[test]
	fn pen_contact_carries_pressure_and_output_coordinates() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let SeatEvent::Pen(event) = super::pen_event(&compositor, &pen(PointerEventKind::Move, PenToolKind::Pen))
		else {
			panic!("expected a pen event");
		};
		assert_eq!((event.x, event.y), (960.0, 270.0));
		assert!(event.contact);
		assert_eq!(event.pressure, Some(0.75));
		assert_eq!(event.distance, None);
		assert_eq!(event.buttons, 0b10);
		let (tx, ty) = event.tilt.expect("rotation and tilt are known");
		assert!((tx - 30.0).abs() < 1e-9 && ty.abs() < 1e-9);
		assert_eq!(event.rotation, Some(45.0));
	}

	#[test]
	fn pen_hover_carries_distance_and_unknown_tilt_is_none() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let mut hover = pen(PointerEventKind::Hover, PenToolKind::Eraser);
		hover.tilt = super::PEN_TILT_UNKNOWN;
		let SeatEvent::Pen(event) = super::pen_event(&compositor, &hover) else {
			panic!("expected a pen event");
		};
		assert_eq!(event.tool, ferriscope::PenTool::Eraser);
		assert!(!event.contact);
		assert_eq!((event.pressure, event.distance), (None, Some(0.75)));
		assert_eq!(event.tilt, None);
	}

	#[test]
	fn pen_lift_buttons_and_leave_map_to_their_events() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let SeatEvent::Pen(up) = super::pen_event(&compositor, &pen(PointerEventKind::Up, PenToolKind::Pen)) else {
			panic!("expected a pen event");
		};
		assert!(!up.contact);
		assert_eq!((up.pressure, up.distance), (None, None));
		assert_eq!(
			super::pen_event(&compositor, &pen(PointerEventKind::ButtonOnly, PenToolKind::Pen)),
			SeatEvent::PenButtons { buttons: 0b10 }
		);
		for kind in [
			PointerEventKind::Cancel,
			PointerEventKind::HoverLeave,
			PointerEventKind::CancelAll,
		] {
			assert_eq!(
				super::pen_event(&compositor, &pen(kind, PenToolKind::Pen)),
				SeatEvent::PenLeave
			);
		}
	}
}
