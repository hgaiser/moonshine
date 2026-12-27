use std::sync::Arc;

use serde::{Deserialize, Serialize};
use strum_macros::FromRepr;
use tokio::sync::mpsc;

use super::pad_sound::{self, PadSound, PadSoundConfig, PadSoundMessage};
use super::virtual_pad::usb::UsbPad;
use super::virtual_pad::{self, Feedback, PadState, ProfileKind, TouchPoint, VirtualPad};
use crate::session::stream::audio::pipewire::pad_card::PadCard;
use crate::session::stream::control::{
	FeedbackCommand,
	feedback::{EnableMotionEventCommand, RumbleCommand, RumbleTriggersCommand, SetLedCommand, TriggerEffectCommand},
};
use crate::usb::vhci::{self, Vhci};

/// Configuration for the hold-to-Home gamepad button remap.
///
/// When enabled, holding the Back/Select button for `hold_ms` emits the
/// Home/Guide button instead. A short tap (released early) still sends Back.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeButtonConfig {
	/// How long (in milliseconds) the Back button must be held before the
	/// Home/Guide button is emitted instead. While held, the Back button is
	/// withheld; a short tap (released before this duration) still emits Back.
	/// Set to 0 to disable the remap entirely (the default).
	pub hold_ms: u64,

	/// Duration (in milliseconds) of the tactile rumble pulse fired when
	/// hold-to-Home activates. Set to 0 to disable the rumble pulse.
	pub rumble_duration_ms: u64,

	/// Rumble intensity for the hold-to-Home activation pulse (0.0-1.0).
	/// 0.0 means no rumble; 1.0 is maximum intensity.
	pub rumble_intensity: f64,

	/// Suppress the physical Home/Guide button from the client gamepad.
	/// When enabled, an actual Home press from the client is dropped so it
	/// doesn't trigger the host's overlay (Steam, desktop, etc.). The
	/// hold-to-Home remap-generated Home is unaffected.
	pub suppress_home: bool,
}

impl Default for HomeButtonConfig {
	fn default() -> Self {
		Self {
			hold_ms: 0,
			rumble_duration_ms: 50,
			rumble_intensity: 0.5,
			suppress_home: false,
		}
	}
}

/// The virtual pad for a client pad of unknown kind that has motion sensors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionProfile {
	/// Such pads get an Xbox pad, and lose their motion sensors.
	Off,
	/// A DualSense (PS5) pad.
	#[default]
	Dualsense,
	/// A DualShock 4 (PS4) pad.
	Dualshock4,
	/// A Switch Pro Controller.
	SwitchPro,
	/// A Steam Controller (the 2026 model). Only Steam and SDL see it: it has no kernel driver.
	SteamController,
}

/// How the virtual DualSense is connected.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DualSenseConnection {
	/// A wired DualSense, on the kernel's USB/IP driver (`vhci-hcd`).
	#[default]
	Usb,
	/// A Bluetooth DualSense, on uhid.
	Bluetooth,
}

/// The virtual pad in place of the wired DualSense, for a client that does not play its haptics.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WithoutHaptics {
	/// A Bluetooth DualSense.
	#[default]
	Bluetooth,
	/// A DualShock 4 (PS4) pad.
	Dualshock4,
}

/// Configuration for gamepad input handling.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadConfig {
	/// Configuration for the hold-to-Home button remap.
	pub home_button: HomeButtonConfig,

	/// The virtual pad for a pad of unknown kind that has a gyroscope or an accelerometer:
	/// `"dualsense"` (the default), `"dualshock4"`, `"switch_pro"`, `"steam_controller"` (Steam
	/// and SDL only: no kernel driver binds it) or `"off"` (an Xbox pad without motion). The other
	/// kinds decide their own virtual pad: Xbox pads get an Xbox pad (with no motion sensors, as on
	/// a real Xbox pad), PlayStation pads a DualSense, Nintendo pads a Switch Pro Controller and
	/// Steam pads a Steam Controller (Moonlight 6.2 and later report a Steam Deck's own controller as
	/// a Steam pad, but not Steam's virtual Xbox pad, which Moonlight gets in the Deck's Game Mode).
	pub motion_profile: MotionProfile,

	/// How a virtual DualSense is connected: `"usb"` (the default), a wired pad with its USB sound
	/// card, or `"bluetooth"`. Some games and Protons do not know the Bluetooth one.
	///
	/// `"usb"` needs the kernel module `vhci-hcd`, and write access to its files, as USB
	/// forwarding does (`[usb]`). Without them, the pad is a Bluetooth one. It also needs a client
	/// that plays the DualSense's haptics: see `without_haptics` for the others.
	pub dualsense: DualSenseConnection,

	/// The virtual pad for a client that does not play the DualSense's haptics, with
	/// `dualsense = "usb"`: `"bluetooth"` (the default), a Bluetooth DualSense, or `"dualshock4"`.
	/// Some games send only haptics to a wired DualSense, and no rumble. GE-Proton shows a Bluetooth
	/// DualSense to them as a wired one, unless `PROTON_DUALSENSE_BT_AS_USB=0` is set. A DualShock 4
	/// does not need that, but has no adaptive triggers.
	pub without_haptics: WithoutHaptics,

	/// The virtual pad the client picked for every one of its pads (`rlGamepad`), in place of
	/// the one each pad's kind gets.
	#[serde(skip)]
	pub(crate) profile_override: Option<super::virtual_pad::ProfileKind>,

	/// The sound cards of the pads, in a session.
	#[serde(skip)]
	pub(crate) sound: Option<PadSoundConfig>,
}

impl GamepadConfig {
	/// The virtual pad for `info`: the client's pick, or the one for its kind.
	pub(super) fn profile_for(&self, info: &GamepadInfo) -> super::virtual_pad::ProfileKind {
		if let Some(profile) = self.profile_override {
			return profile;
		}
		if self.lacks_haptics(info) && self.without_haptics == WithoutHaptics::Dualshock4 {
			return ProfileKind::DualShock4;
		}
		info.profile(self.motion_profile)
	}

	/// Whether `info` would get a wired DualSense, but its client does not play the haptics. A game
	/// may play only the haptics on a wired one, and no rumble: the user would feel nothing.
	fn lacks_haptics(&self, info: &GamepadInfo) -> bool {
		let profile = (self.profile_override).unwrap_or_else(|| info.profile(self.motion_profile));
		profile == ProfileKind::DualSense && self.dualsense == DualSenseConnection::Usb && !info.has_haptics()
	}

	/// How a virtual DualSense for `info` is connected: a client that does not play the haptics
	/// never gets a wired one.
	pub(super) fn connection_for(&self, info: &GamepadInfo) -> DualSenseConnection {
		if info.has_haptics() {
			self.dualsense
		} else {
			DualSenseConnection::Bluetooth
		}
	}
}

#[derive(Debug, FromRepr)]
#[repr(u8)]
pub(crate) enum GamepadKind {
	Unknown = 0x00,
	Xbox = 0x01,
	PlayStation = 0x02,
	Nintendo = 0x03,
	/// A Steam Controller or Steam Deck: an Xbox layout with touchpads and motion sensors.
	Steam = 0x04,
}

#[derive(Copy, Clone, Debug)]
#[repr(u16)]
enum GamepadCapability {
	/// Reports values between 0x00 and 0xFF for trigger axes.
	_AnalogTriggers = 0x01,

	/// Can rumble.
	_Rumble = 0x02,

	/// Can rumble triggers.
	TriggerRumble = 0x04,

	/// Reports touchpad events.
	_Touchpad = 0x08,

	/// Can report accelerometer events.
	Acceleration = 0x10,

	/// Can report gyroscope events.
	Gyro = 0x20,

	/// Reports battery state.
	_BatteryState = 0x40,

	// Can set RGB LED state.
	_RgbLed = 0x80,

	/// Has two touchpads (left and right, such as a Steam Deck); touch events name the touchpad.
	DualTouchpad = 0x100,

	/// A Steam Controller whose client plays the host's haptic reports on the real pad.
	SteamHaptic = 0x800,

	/// A Steam Controller whose client applies the host's settings writes to the real pad.
	SteamSettings = 0x2000,
}

#[derive(Debug)]
pub(crate) struct GamepadInfo {
	pub index: u8,
	kind: GamepadKind,
	capabilities: u16,
	_supported_buttons: u32,
	/// Which physical controller it is, when the client said so.
	pub identity: Option<ControllerIdentity>,
}

/// Which physical controller a client's gamepad is (input packet 0x55000080): controller u8,
/// reserved u8, then the USB vendor and product ID, little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControllerIdentity {
	pub index: u8,
	pub vendor: u16,
	pub product: u16,
}

impl ControllerIdentity {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		if buffer.len() < 6 {
			tracing::warn!(
				"Expected at least 6 bytes for a controller identity, got {}.",
				buffer.len()
			);
			return Err(());
		}
		let index = buffer[0];
		if index >= 16 {
			tracing::warn!("Controller identity for controller {index}, but there are only 16.");
			return Err(());
		}
		Ok(Self {
			index,
			vendor: u16::from_le_bytes([buffer[2], buffer[3]]),
			product: u16::from_le_bytes([buffer[4], buffer[5]]),
		})
	}

	/// The virtual pad closest to this controller, if Moonshine has one.
	fn profile(&self) -> Option<ProfileKind> {
		match (self.vendor, self.product) {
			// DualShock 4 (both models) and its wireless adapter.
			(0x054C, 0x05C4 | 0x09CC | 0x0BA0) => Some(ProfileKind::DualShock4),
			// DualSense and DualSense Edge.
			(0x054C, 0x0CE6 | 0x0DF2) => Some(ProfileKind::DualSense),
			(0x057E, _) => Some(ProfileKind::SwitchPro),
			(0x28DE, _) => Some(ProfileKind::SteamController),
			(0x045E, _) => Some(ProfileKind::XboxOne),
			_ => None,
		}
	}
}

impl GamepadInfo {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // kind
			+ std::mem::size_of::<u16>() // capabilities
			+ std::mem::size_of::<u32>() // supported_buttons
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadInfo, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			kind: GamepadKind::from_repr(buffer[1])
				.ok_or_else(|| tracing::warn!("Unknown gamepad kind: {}", buffer[1]))?,
			capabilities: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			_supported_buttons: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			identity: None,
		})
	}

	/// The arrival a prepared controller (`rlControllers`) announced; `None` for an unknown kind.
	pub fn prepared(controller: &crate::extensions::PreparedController) -> Option<Self> {
		Some(Self {
			index: controller.index,
			kind: GamepadKind::from_repr(controller.kind)?,
			capabilities: controller.capabilities,
			_supported_buttons: controller.buttons,
			identity: None,
		})
	}

	pub fn default_for_index(index: u8) -> Self {
		Self {
			index,
			kind: GamepadKind::Unknown,
			capabilities: 0,
			_supported_buttons: 0,
			identity: None,
		}
	}

	fn has_capability(&self, capability: GamepadCapability) -> bool {
		(self.capabilities & capability as u16) != 0
	}

	/// Whether the client plays the DualSense's haptics.
	fn has_haptics(&self) -> bool {
		self.capabilities & pad_sound::HAPTICS_CAPABILITY != 0
	}

	/// The virtual pad for this pad.
	pub(super) fn profile(&self, motion_profile: MotionProfile) -> ProfileKind {
		if let Some(profile) = self.identity.and_then(|identity| identity.profile()) {
			return profile;
		}
		match self.kind {
			GamepadKind::Xbox => return ProfileKind::XboxOne,
			GamepadKind::PlayStation => return ProfileKind::DualSense,
			GamepadKind::Nintendo => return ProfileKind::SwitchPro,
			GamepadKind::Steam => return ProfileKind::SteamController,
			GamepadKind::Unknown => {},
		}
		let has_motion =
			self.has_capability(GamepadCapability::Gyro) || self.has_capability(GamepadCapability::Acceleration);
		if !has_motion {
			return ProfileKind::XboxOne;
		}
		match motion_profile {
			MotionProfile::Off => ProfileKind::XboxOne,
			MotionProfile::Dualsense => ProfileKind::DualSense,
			MotionProfile::Dualshock4 => ProfileKind::DualShock4,
			MotionProfile::SwitchPro => ProfileKind::SwitchPro,
			MotionProfile::SteamController => ProfileKind::SteamController,
		}
	}
}

#[derive(Debug)]
pub(crate) struct GamepadTouch {
	pub index: u8,
	event_type: u8,
	// zero: u8, // Alignment/reserved
	/// The touchpad, for pads with two touchpads: 0 is the left one, 1 the right one.
	touchpad: u8,
	pointer_id: u32,
	pub x: f32,
	pub y: f32,
	_pressure: f32,
}

impl GamepadTouch {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // event_type
			+ std::mem::size_of::<u8>()  // zero
			+ std::mem::size_of::<u8>()  // touchpad
			+ std::mem::size_of::<u32>() // pointer_id
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // pressure
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadTouch, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			event_type: buffer[1],
			// zero: buffer[2],
			touchpad: buffer[3],
			pointer_id: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			x: f32::from_le_bytes(buffer[8..12].try_into().unwrap()).clamp(0.0, 1.0),
			y: f32::from_le_bytes(buffer[12..16].try_into().unwrap()).clamp(0.0, 1.0),
			_pressure: f32::from_le_bytes(buffer[16..20].try_into().unwrap()).clamp(0.0, 1.0),
		})
	}
}

#[derive(Debug)]
pub(crate) struct GamepadUpdate {
	pub index: u16,
	pub active_gamepad_mask: u16,
	button_flags: u32,
	left_trigger: u8,
	right_trigger: u8,
	left_stick: (i16, i16),
	right_stick: (i16, i16),
}

impl GamepadUpdate {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u16>()   // header
			+ std::mem::size_of::<u16>() // index
			+ std::mem::size_of::<u16>() // active gamepad mask
			+ std::mem::size_of::<u16>() // mid B
			+ std::mem::size_of::<u16>() // button flags
			+ std::mem::size_of::<u8>()  // left trigger
			+ std::mem::size_of::<u8>()  // right trigger
			+ std::mem::size_of::<i16>() // left stick x
			+ std::mem::size_of::<i16>() // left stick y
			+ std::mem::size_of::<i16>() // right stick x
			+ std::mem::size_of::<i16>() // right stick y
			+ std::mem::size_of::<i16>() // tail a
			+ std::mem::size_of::<i16>() // button flags 2
			+ std::mem::size_of::<i16>() // tail b
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadUpdate, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			active_gamepad_mask: u16::from_le_bytes(buffer[4..6].try_into().unwrap()),
			button_flags: u16::from_le_bytes(buffer[8..10].try_into().unwrap()) as u32
				| (u16::from_le_bytes(buffer[22..24].try_into().unwrap()) as u32) << 16,
			left_trigger: buffer[10],
			right_trigger: buffer[11],
			left_stick: (
				i16::from_le_bytes(buffer[12..14].try_into().unwrap()),
				i16::from_le_bytes(buffer[14..16].try_into().unwrap()),
			),
			right_stick: (
				i16::from_le_bytes(buffer[16..18].try_into().unwrap()),
				i16::from_le_bytes(buffer[18..20].try_into().unwrap()),
			),
		})
	}

	pub fn button_flags(&self) -> u32 {
		self.button_flags
	}
}

/// Moonlight's motion types (`LI_MOTION_TYPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MotionType {
	/// m/s², gravity included.
	Acceleration = 0x01,
	/// Degrees per second.
	Gyroscope = 0x02,
}

#[derive(Debug)]
pub(crate) struct GamepadMotion {
	pub index: u8,
	motion_type: MotionType,
	// zero: [u8; 2], // Alignment/reserved
	x: f32,
	y: f32,
	z: f32,
}

impl GamepadMotion {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // motion type
			+ std::mem::size_of::<u16>() // alignment/reserved
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // z
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadMotion, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			motion_type: match buffer[1] {
				1 => MotionType::Acceleration,
				2 => MotionType::Gyroscope,
				_ => {
					tracing::warn!("Unknown gamepad motion type: {}", buffer[1]);
					return Err(());
				},
			},
			// zero: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			x: f32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			y: f32::from_le_bytes(buffer[8..12].try_into().unwrap()),
			z: f32::from_le_bytes(buffer[12..16].try_into().unwrap()),
		})
	}
}

#[derive(Debug, FromRepr)]
#[repr(u8)]
enum BatteryState {
	Unknown = 0x00,
	NotPresent = 0x01,
	Discharging = 0x02,
	Charging = 0x03,
	NotCharging = 0x04,
	Full = 0x05,
	PercentageUnknown = 0xFF,
}

#[derive(Debug)]
pub(crate) struct GamepadBattery {
	pub index: u8,
	battery_state: BatteryState,
	battery_percentage: u8,
}

impl GamepadBattery {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // battery state
			+ std::mem::size_of::<u8>() // battery percentage
			+ std::mem::size_of::<u8>() // padding
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadBattery, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			battery_state: BatteryState::from_repr(buffer[1])
				.ok_or_else(|| tracing::warn!("Unknown battery state: {}", buffer[1]))?,
			battery_percentage: buffer[2],
		})
	}
}

pub(crate) struct Gamepad {
	/// The virtual pad that buttons, sticks, triggers, touchpad and motion go to.
	pad: Pad,
	/// The pad stands in for a wired DualSense, as its client did not play the haptics.
	lacks_haptics: bool,
	/// The next touch contact number (7 bits).
	next_touch_id: u8,
	/// Where the client's touches go on the virtual pad.
	touch_layout: TouchLayout,
	/// The pad's number among the session's pads.
	number: u8,
	/// A DualSense's sound, and its card, once the client has a pad that plays it.
	sound: Option<(Arc<PadSound>, PadSoundConfig)>,
	card: Option<PadCard>,
}

/// How the virtual pad is made.
pub(crate) enum Pad {
	Uhid(VirtualPad),
	/// A wired DualSense.
	Usb(UsbPad),
}

impl Pad {
	/// Change the state and send it.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		match self {
			Self::Uhid(pad) => pad.update(change),
			Self::Usb(pad) => pad.update(change),
		}
	}

	/// The pad's nodes, once the driver made them (see [`VirtualPad::nodes`]).
	pub fn nodes(&self) -> Vec<String> {
		match self {
			Self::Uhid(pad) => pad.nodes(),
			Self::Usb(pad) => pad.nodes().to_vec(),
		}
	}

	/// The sysfs path of the pad's own sound card, for a wired pad.
	fn sound_card(&self) -> Option<&str> {
		match self {
			Self::Uhid(_) => None,
			Self::Usb(pad) => pad.sound_card(),
		}
	}
}

/// Where the client's touches go on the virtual pad's touch points ([`PadState::touch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TouchLayout {
	/// Each finger (pointer 0 and 1) has its own point on the whole touchpad.
	Fingers,
	/// Two touchpads on a pad with one: the left one is the touchpad's left half, the right one
	/// its right half.
	Halves,
	/// The Steam Controller's trackpads: point 0 is the right one, point 1 the left one. A client
	/// with one touchpad has only the right one.
	Trackpads { dual: bool },
}

impl TouchLayout {
	fn new(profile: ProfileKind, dual_touchpad: bool) -> Self {
		match profile {
			ProfileKind::SteamController => Self::Trackpads { dual: dual_touchpad },
			_ if dual_touchpad => Self::Halves,
			_ => Self::Fingers,
		}
	}

	/// The touch point and the X position for a touch, or `None` to ignore the touch.
	fn place(self, touch: &GamepadTouch) -> Option<(usize, f32)> {
		let finger = usize::try_from(touch.pointer_id).ok()?;
		match self {
			Self::Fingers => (finger < 2).then_some((finger, touch.x)),
			Self::Halves => match touch.touchpad {
				pad @ (0 | 1) if finger == 0 => Some((usize::from(pad), (f32::from(pad) + touch.x) / 2.0)),
				_ => None,
			},
			Self::Trackpads { dual: true } => match touch.touchpad {
				0 if finger == 0 => Some((1, touch.x)),
				1 if finger == 0 => Some((0, touch.x)),
				_ => None,
			},
			Self::Trackpads { dual: false } => (finger == 0).then_some((0, touch.x)),
		}
	}
}

impl Gamepad {
	/// `device_tag` becomes the start of the pad's `phys`, so the udev rule and the sandbox's device
	/// task can recognize the session's pads. The pad's address (its `uniq`) and the end of its
	/// `phys` are `number`, its number among the session's pads: the owner's index for the
	/// owner's pads, so their identity (Steam's saved settings, SDL's serial) stays the same, and a
	/// number of their own for a guest's, so that no two pads look like one controller.
	pub async fn new(
		info: &GamepadInfo,
		number: u8,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		device_tag: &str,
		config: &GamepadConfig,
	) -> Result<Self, ()> {
		let kind = config.profile_for(info);
		let mac = [0x00, 0x11, 0x22, 0x33, number, 0x00];
		let phys = format!("{device_tag}{number}");
		// The udev rule recognizes the sandbox's input nodes by this name or by the HID device's
		// `phys`. Games show the name that SDL or Steam give the vendor and product ID instead.
		let name = format!("{}{}", kind.name(), crate::sandbox::NAME_SUFFIX);

		let id = u16::from(info.index);
		let trigger_rumble = info.has_capability(GamepadCapability::TriggerRumble);
		let steam_haptic = info.has_capability(GamepadCapability::SteamHaptic);
		let steam_settings = info.has_capability(GamepadCapability::SteamSettings);
		let sound = (config.sound.clone())
			.filter(|_| kind == ProfileKind::DualSense)
			.map(|config| {
				let sound = PadSound::new(id, config.microphone, feedback_tx.clone());
				(Arc::new(sound), config)
			});
		let on_feedback = {
			let feedback_tx = feedback_tx.clone();
			let sound = sound.as_ref().map(|(sound, _)| sound.clone());
			move |feedback| {
				let feedback = match (feedback, &sound) {
					(Feedback::Sound { stream, frames }, Some(sound)) => return sound.play(stream, &frames),
					(Feedback::SoundControl(fields), Some(sound)) => return sound.control(fields),
					(Feedback::Sound { .. } | Feedback::SoundControl(_), None) => return,
					(feedback, _) => feedback,
				};
				let wanted = match feedback {
					// Only clients that say their pad has trigger motors expect trigger rumble.
					Feedback::TriggerRumble { .. } => trigger_rumble,
					// A client that plays the Steam Controller's haptic reports gets its rumble
					// report as one of them, so not as rumble too.
					Feedback::Rumble { .. } => !(steam_haptic && kind == ProfileKind::SteamController),
					Feedback::SteamHaptic(_) => steam_haptic,
					Feedback::SteamSettings { .. } => steam_settings,
					_ => true,
				};
				if !wanted {
					return;
				}
				let _ = feedback_tx.blocking_send(feedback_command(id, feedback));
			}
		};
		let vhci = Vhci::new(vhci::CONTROLLER);
		let lacks_haptics = config.lacks_haptics(info);
		if lacks_haptics {
			tracing::info!(
				index = info.index,
				profile = ?kind,
				"The client does not play the DualSense's haptics, so its pad is not a wired DualSense: some games would not rumble. See `without_haptics` in the configuration."
			);
		}
		let wired = if kind != ProfileKind::DualSense || config.connection_for(info) != DualSenseConnection::Usb {
			None
		} else if !vhci.available() {
			tracing::info!(
				"The virtual DualSense is a Bluetooth one: a wired one needs the kernel module vhci-hcd, and write access to its files."
			);
			None
		} else {
			let (tag, on_feedback) = (device_tag.to_string(), on_feedback.clone());
			tokio::task::spawn_blocking(move || UsbPad::new(vhci, &tag, mac, on_feedback))
				.await
				.unwrap_or_else(|e| Err(std::io::Error::other(e)))
				.map_err(|e| tracing::warn!("Failed to create a wired DualSense, using a Bluetooth one: {e}"))
				.ok()
		};
		let pad = match wired {
			Some(pad) => Pad::Usb(pad),
			None => Pad::Uhid(
				VirtualPad::new(kind, &name, &phys, mac, on_feedback)
					.map_err(|e| tracing::warn!("Failed to create gamepad: {e}"))?,
			),
		};
		tracing::info!(
			index = info.index,
			client_kind = ?info.kind,
			capabilities = format_args!("{:#06x}", info.capabilities),
			profile = ?kind,
			wired = matches!(pad, Pad::Usb(_)),
			"Gamepad connected."
		);

		if kind.has_motion() {
			// Ask the client for gyroscope and accelerometer events.
			for motion_type in [MotionType::Acceleration, MotionType::Gyroscope] {
				let _ = feedback_tx
					.send(FeedbackCommand::EnableMotionEvent(EnableMotionEventCommand {
						id,
						report_rate: 100,
						motion_type: motion_type as u8,
					}))
					.await;
			}
		}

		let touch_layout = TouchLayout::new(kind, info.has_capability(GamepadCapability::DualTouchpad));
		let mut gamepad = Self {
			pad,
			lacks_haptics,
			number,
			next_touch_id: 0,
			touch_layout,
			sound,
			card: None,
		};
		gamepad.set_capabilities(info);
		Ok(gamepad)
	}

	/// Whether the pad stands in for a wired DualSense, and its client now plays the haptics. When
	/// the haptics go, the pad stays, as games do not expect it to go.
	pub fn gains_haptics(&self, info: &GamepadInfo) -> bool {
		self.lacks_haptics && info.has_haptics()
	}

	/// The client announced the pad, or announced it again because its sound came or went. A card
	/// stays as long as the pad, as games do not expect it to go.
	pub fn set_capabilities(&mut self, info: &GamepadInfo) {
		let Some((sound, config)) = &self.sound else {
			return;
		};
		let haptics = info.has_haptics();
		sound.set_haptics(haptics);
		if haptics && self.card.is_none() {
			self.card = PadCard::new(&config.socket, self.number, self.pad.sound_card(), sound.clone())
				.map_err(|e| tracing::warn!("Failed to make a pad's sound card: {e}"))
				.ok();
		}
	}

	/// Apply button flags to the gamepad.
	pub fn set_pressed(&self, button_flags: u32) {
		self.pad.update(|state| state.buttons = button_flags);
	}

	/// Apply a gamepad update (sticks, triggers) to the device.
	pub fn apply_update(&self, update: &GamepadUpdate) {
		self.pad.update(|state| {
			state.left_stick = update.left_stick;
			state.right_stick = update.right_stick;
			state.left_trigger = update.left_trigger;
			state.right_trigger = update.right_trigger;
		});
	}

	pub fn touch(&mut self, touch: &GamepadTouch) {
		// The touch event types.
		const DOWN: u8 = 0x01;
		const UP: u8 = 0x02;
		const MOVE: u8 = 0x03;
		const CANCEL: u8 = 0x04;
		const HOVER_LEAVE: u8 = 0x06;
		const CANCEL_ALL: u8 = 0x07;

		let pressed = match touch.event_type {
			DOWN | MOVE => true,
			UP | CANCEL | HOVER_LEAVE => false,
			CANCEL_ALL => {
				self.pad
					.update(|state| state.touch.iter_mut().for_each(|point| point.active = false));
				return;
			},
			// Hover and button-only events do not touch the pad.
			_ => return,
		};
		let Some((slot, x)) = self.touch_layout.place(touch) else {
			return;
		};
		let next_touch_id = &mut self.next_touch_id;
		self.pad.update(|state| {
			let point = &mut state.touch[slot];
			if !pressed {
				point.active = false;
				return;
			}
			if !point.active {
				// A new contact gets a new number.
				*next_touch_id = (*next_touch_id + 1) & 0x7F;
				point.id = *next_touch_id;
			}
			*point = TouchPoint {
				id: point.id,
				active: true,
				x,
				y: touch.y,
			};
		});
	}

	pub fn set_motion(&self, motion: &GamepadMotion) {
		let values = [motion.x, motion.y, motion.z];
		self.pad.update(|state| match motion.motion_type {
			MotionType::Acceleration => state.accel = values,
			MotionType::Gyroscope => state.gyro = values,
		});
	}

	/// What the client says about the pad's sound.
	pub fn sound_message(&self, message: &PadSoundMessage) {
		if let Some((sound, _)) = &self.sound {
			match message {
				PadSoundMessage::Status { flags, .. } => sound.set_status(*flags),
				PadSoundMessage::Microphone { samples, .. } => sound.record(samples),
			}
		}
	}

	pub fn set_battery(&self, gamepad_battery: &GamepadBattery) {
		let battery_state = match gamepad_battery.battery_state {
			BatteryState::Discharging => virtual_pad::BatteryState::Discharging,
			BatteryState::Charging => virtual_pad::BatteryState::Charging,
			BatteryState::Full => virtual_pad::BatteryState::Full,
			BatteryState::NotPresent | BatteryState::NotCharging | BatteryState::Unknown => return,
			BatteryState::PercentageUnknown => {
				tracing::warn!("Unknown battery state: {:?}", gamepad_battery.battery_state);
				return;
			},
		};
		let percentage = gamepad_battery.battery_percentage;
		self.pad.update(|state| {
			state.battery_state = battery_state;
			if percentage != 0xFF {
				state.battery_percent = percentage.min(100);
			}
		});
	}
}

/// The message to the client for a pad's feedback.
fn feedback_command(id: u16, feedback: Feedback) -> FeedbackCommand {
	match feedback {
		Feedback::Rumble {
			low_frequency,
			high_frequency,
		} => FeedbackCommand::Rumble(RumbleCommand {
			id,
			low_frequency,
			high_frequency,
		}),
		Feedback::TriggerRumble { left, right } => {
			FeedbackCommand::RumbleTriggers(RumbleTriggersCommand { id, left, right })
		},
		Feedback::Led { red, green, blue } => FeedbackCommand::SetLed(SetLedCommand {
			id,
			rgb: (red, green, blue),
		}),
		Feedback::TriggerEffect {
			flags,
			type_left,
			type_right,
			left,
			right,
		} => FeedbackCommand::TriggerEffect(TriggerEffectCommand {
			id,
			trigger_event_flags: flags,
			type_left,
			type_right,
			left,
			right,
		}),
		Feedback::Sound { .. } | Feedback::SoundControl(_) => unreachable!("a pad's sound has its own way"),
		// Controller u16, length u8, the report padded to 12 bytes.
		Feedback::SteamHaptic(report) => {
			let mut body = Vec::with_capacity(15);
			body.extend(id.to_le_bytes());
			body.push(report.len() as u8);
			body.extend(&report);
			body.resize(15, 0);
			FeedbackCommand::Extension {
				kind: STEAM_HAPTIC_MESSAGE,
				body,
			}
		},
		// Controller u16, command u8, count u8, the triples padded to 27 bytes.
		Feedback::SteamSettings { command, triples } => {
			let mut body = Vec::with_capacity(31);
			body.extend(id.to_le_bytes());
			body.push(command);
			body.push(triples.len() as u8);
			body.extend(triples.iter().flatten());
			body.resize(31, 0);
			FeedbackCommand::Extension {
				kind: STEAM_SETTINGS_MESSAGE,
				body,
			}
		},
	}
}

/// Control message type of a Steam Controller haptic report for the client's pad.
const STEAM_HAPTIC_MESSAGE: u16 = 0x5504;

/// Control message type of a Steam Controller settings write for the client's pad.
const STEAM_SETTINGS_MESSAGE: u16 = 0x5505;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_identity_picks_the_closest_pad() {
		let identity = ControllerIdentity::from_bytes(&[2, 0, 0x4C, 0x05, 0xCC, 0x09, 0, 0]).unwrap();
		assert_eq!(
			identity,
			ControllerIdentity {
				index: 2,
				vendor: 0x054C,
				product: 0x09CC
			}
		);
		// A PlayStation family pad that is a DualShock 4 gets a DualShock 4.
		let mut pad = info(0x02, 0);
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualSense);
		pad.identity = Some(identity);
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualShock4);
		// An unknown controller keeps its family's pad.
		pad.identity = Some(ControllerIdentity {
			index: 2,
			vendor: 0x1234,
			product: 0x5678,
		});
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualSense);
		assert!(ControllerIdentity::from_bytes(&[16, 0, 0, 0, 0, 0]).is_err());
	}

	#[test]
	fn the_dualsense_is_a_wired_pad_by_default() {
		let config: GamepadConfig = toml::from_str("").unwrap();
		assert_eq!(config.dualsense, DualSenseConnection::Usb);
		let config: GamepadConfig = toml::from_str("dualsense = \"bluetooth\"").unwrap();
		assert_eq!(config.dualsense, DualSenseConnection::Bluetooth);
	}

	fn info(kind: u8, capabilities: u16) -> GamepadInfo {
		let mut bytes = vec![0, kind];
		bytes.extend_from_slice(&capabilities.to_le_bytes());
		bytes.extend_from_slice(&0u32.to_le_bytes());
		GamepadInfo::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn profile_follows_kind_and_motion() {
		const GYRO: u16 = GamepadCapability::Gyro as u16;
		const ACCEL: u16 = GamepadCapability::Acceleration as u16;
		let off = MotionProfile::Off;
		assert_eq!(info(0x01, GYRO).profile(off), ProfileKind::XboxOne);
		assert_eq!(info(0x02, 0).profile(off), ProfileKind::DualSense);
		assert_eq!(info(0x03, 0).profile(off), ProfileKind::SwitchPro);
		assert_eq!(info(0x04, GYRO | ACCEL).profile(off), ProfileKind::SteamController);
		assert_eq!(info(0x04, 0).profile(off), ProfileKind::SteamController);
		assert_eq!(info(0x00, GYRO | ACCEL).profile(off), ProfileKind::XboxOne);

		// Xbox pads stay Xbox pads, even with a gyroscope.
		assert_eq!(info(0x01, GYRO).profile(MotionProfile::Dualsense), ProfileKind::XboxOne);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::Dualshock4),
			ProfileKind::DualShock4
		);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::SteamController),
			ProfileKind::SteamController
		);
		assert_eq!(
			info(0x00, ACCEL).profile(MotionProfile::Dualsense),
			ProfileKind::DualSense
		);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::SwitchPro),
			ProfileKind::SwitchPro
		);
		// Without sensors, the kind decides; PlayStation, Nintendo and Steam pads keep their own.
		assert_eq!(info(0x01, 0).profile(MotionProfile::Dualsense), ProfileKind::XboxOne);
		assert_eq!(
			info(0x03, GYRO).profile(MotionProfile::Dualsense),
			ProfileKind::SwitchPro
		);
	}

	/// The pad for a PlayStation controller, with and without the haptics.
	fn playstation_pads(config: &str) -> [(ProfileKind, DualSenseConnection); 2] {
		let config: GamepadConfig = toml::from_str(config).unwrap();
		[0x80FB, 0x00FB].map(|capabilities| {
			let info = info(0x02, capabilities);
			(config.profile_for(&info), config.connection_for(&info))
		})
	}

	#[test]
	fn a_client_without_haptics_gets_a_bluetooth_dualsense() {
		assert_eq!(
			playstation_pads(""),
			[
				(ProfileKind::DualSense, DualSenseConnection::Usb),
				(ProfileKind::DualSense, DualSenseConnection::Bluetooth),
			]
		);
	}

	#[test]
	fn a_client_without_haptics_can_get_a_dualshock_4() {
		let config = "without_haptics = \"dualshock4\"";
		let [with, without] = playstation_pads(config);
		assert_eq!(with, (ProfileKind::DualSense, DualSenseConnection::Usb));
		assert_eq!(without.0, ProfileKind::DualShock4);
		// The other pads do not depend on the haptics.
		let config: GamepadConfig = toml::from_str(config).unwrap();
		assert_eq!(config.profile_for(&info(0x01, 0)), ProfileKind::XboxOne);
		assert_eq!(config.profile_for(&info(0x03, 0)), ProfileKind::SwitchPro);
	}

	#[test]
	fn a_bluetooth_dualsense_does_not_depend_on_the_haptics() {
		assert_eq!(
			playstation_pads("dualsense = \"bluetooth\""),
			[(ProfileKind::DualSense, DualSenseConnection::Bluetooth); 2]
		);
	}

	#[test]
	fn a_dualsense_the_client_picked_stays_one_without_haptics() {
		let config = GamepadConfig {
			profile_override: Some(ProfileKind::DualSense),
			..Default::default()
		};
		assert_eq!(config.profile_for(&info(0x02, 0x00FB)), ProfileKind::DualSense);
		assert_eq!(
			config.connection_for(&info(0x02, 0x00FB)),
			DualSenseConnection::Bluetooth
		);
	}

	fn touch(touchpad: u8, pointer_id: u32, x: f32) -> GamepadTouch {
		let mut bytes = vec![0, 0x01, 0, touchpad];
		bytes.extend(pointer_id.to_le_bytes());
		for value in [x, 0.5, 1.0f32] {
			bytes.extend(value.to_le_bytes());
		}
		GamepadTouch::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn touch_layouts() {
		// One touchpad: each finger has its own point.
		let fingers = TouchLayout::new(ProfileKind::DualSense, false);
		assert_eq!(fingers.place(&touch(0, 1, 0.25)), Some((1, 0.25)));
		assert_eq!(fingers.place(&touch(0, 2, 0.25)), None);
		// Two touchpads on a DualSense: the halves of its touchpad.
		let halves = TouchLayout::new(ProfileKind::DualSense, true);
		assert_eq!(halves.place(&touch(0, 0, 0.5)), Some((0, 0.25)));
		assert_eq!(halves.place(&touch(1, 0, 0.5)), Some((1, 0.75)));
		// A Steam Controller: the left touchpad is point 1, the right one point 0.
		let trackpads = TouchLayout::new(ProfileKind::SteamController, true);
		assert_eq!(trackpads.place(&touch(0, 0, 0.5)), Some((1, 0.5)));
		assert_eq!(trackpads.place(&touch(1, 0, 0.5)), Some((0, 0.5)));
		// With one touchpad, it is the right trackpad.
		let right = TouchLayout::new(ProfileKind::SteamController, false);
		assert_eq!(right.place(&touch(0, 0, 0.5)), Some((0, 0.5)));
		assert_eq!(right.place(&touch(0, 1, 0.5)), None);
	}
}
