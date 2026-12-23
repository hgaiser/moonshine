use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode, PeerState};

use crate::session::stream::client_ids::Connect;
use guests::{ConnectedGuest, ConnectedGuests, GuestLinks};
pub use guests::{GuestJoin, GuestPermission};

use self::input::gamepad::GamepadConfig;
use self::input::pad_sound;
pub(crate) use self::{feedback::FeedbackCommand, input::InputHandler};
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionKeysReceiver;
use crate::session::accessibility::FocusWatch;
use crate::session::compositor::{
	frame::{HdrMetadata, HdrModeState},
	input::CompositorInput,
};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartSignal;
use crate::session::stream::cipher::Aead;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::host_timing::{self, CLOCK_SYNC_MESSAGE, HOST_TIMING_MESSAGE};
use crate::session::stream::video::pipeline_rates::{self, PIPELINE_RATES_MESSAGE, RateReports};
use ferriscope::TextFieldChange;

pub(crate) mod capture_timing;
pub(crate) mod clipboard;
pub(crate) mod cursor;
pub(crate) mod display_caps;
pub(crate) mod extension;
mod feedback;
mod guest_rate;
pub(crate) mod guests;
pub(crate) mod input;
pub(crate) mod keyboard_layout;
pub(crate) mod launch_curtain;
pub(crate) mod phase_lock;
pub(crate) mod repeat_input;
mod roaming;
pub(crate) mod screen_change;
pub(crate) mod text_field;

/// When a client was last heard from. The session stops after `stream_timeout` without a client:
/// Moonlight's pings and an attached browser both keep it alive.
#[derive(Clone, Debug)]
pub(crate) struct KeepAlive(Arc<std::sync::Mutex<Instant>>);

impl KeepAlive {
	pub fn new() -> Self {
		Self(Arc::new(std::sync::Mutex::new(Instant::now())))
	}

	/// A client is there now.
	pub fn touch(&self) {
		*self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
	}

	/// Time since a client was last there.
	pub fn elapsed(&self) -> Duration {
		self.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.elapsed()
	}
}

/// Configuration for the control stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlStreamConfig {
	/// Port to use for streaming control data.
	pub port: u16,

	/// Configuration for gamepad input remapping (e.g. hold-to-Home).
	pub gamepad: GamepadConfig,

	/// What happens when another paired device joins the game the owner's device streams:
	/// `off` (it streams beside the owner with its own permissions), `ask` (the owner lets it in
	/// as a guest) or `allow` (it joins as a guest at once).
	pub guest_join: GuestJoin,

	/// What a guest may do when the owner chose nothing else: `view`, `controller` (its own
	/// controllers) or `controller-keyboard-mouse` (also the shared keyboard and the pointer).
	/// The device's own permissions still apply.
	pub guest_permission: GuestPermission,

	/// Seconds the session waits for the owner's device while a guest streams. When the owner's
	/// device leaves and no guest streams, the session ends after the stream timeout as before.
	/// 0 lets the session end after the stream timeout also while guests stream.
	pub owner_away: u64,

	/// The commands a device with the permission may run (`[[stream.control.command]]`).
	#[serde(rename = "command", skip_serializing_if = "Vec::is_empty")]
	pub commands: Vec<crate::server_commands::ServerCommand>,

	/// Let the device that plays pause the game's processes and resume them (Nightjar's Quick
	/// Suspend), and a device with the launch permission resume them. A paused game keeps its
	/// memory but uses no CPU or GPU time.
	pub quick_suspend: bool,
}

impl Default for ControlStreamConfig {
	fn default() -> Self {
		Self {
			port: 47999,
			gamepad: GamepadConfig::default(),
			guest_join: GuestJoin::default(),
			guest_permission: GuestPermission::default(),
			owner_away: guests::OWNER_AWAY,
			commands: Vec::new(),
			quick_suspend: false,
		}
	}
}

const ENCRYPTION_TAG_LENGTH: usize = 16;
// Sequence number + tag + control message id.
const MINIMUM_ENCRYPTED_LENGTH: usize = 4 + ENCRYPTION_TAG_LENGTH + 4;

#[repr(u16)]
enum ControlMessageType {
	Encrypted = 0x0001,
	TerminationExtended = 0x0109,
	RumbleData = 0x010b,
	HdrMode = 0x010e,
	Ping = 0x0200,
	LossStats = 0x0201,
	FrameStats = 0x0204,
	InputData = 0x0206,
	RequestIdrFrame = 0x0302,
	InvalidateReferenceFrames = 0x0301,
	StartB = 0x0307,
	LtrFrameAck = 0x0350,
	RumbleTriggers = 0x5500,
	SetMotionEvent = 0x5501,
	SetRgbLed = 0x5502,
	SetTriggerEffect = 0x5503,
}

impl TryFrom<u16> for ControlMessageType {
	type Error = ();

	fn try_from(v: u16) -> Result<Self, Self::Error> {
		match v {
			x if x == Self::Encrypted as u16 => Ok(Self::Encrypted),
			x if x == Self::TerminationExtended as u16 => Ok(Self::TerminationExtended),
			x if x == Self::RumbleData as u16 => Ok(Self::RumbleData),
			x if x == Self::HdrMode as u16 => Ok(Self::HdrMode),
			x if x == Self::Ping as u16 => Ok(Self::Ping),
			x if x == Self::LossStats as u16 => Ok(Self::LossStats),
			x if x == Self::FrameStats as u16 => Ok(Self::FrameStats),
			x if x == Self::InputData as u16 => Ok(Self::InputData),
			x if x == Self::RequestIdrFrame as u16 => Ok(Self::RequestIdrFrame),
			x if x == Self::InvalidateReferenceFrames as u16 => Ok(Self::InvalidateReferenceFrames),
			x if x == Self::StartB as u16 => Ok(Self::StartB),
			x if x == Self::LtrFrameAck as u16 => Ok(Self::LtrFrameAck),
			x if x == Self::RumbleTriggers as u16 => Ok(Self::RumbleTriggers),
			x if x == Self::SetMotionEvent as u16 => Ok(Self::SetMotionEvent),
			x if x == Self::SetRgbLed as u16 => Ok(Self::SetRgbLed),
			x if x == Self::SetTriggerEffect as u16 => Ok(Self::SetTriggerEffect),
			_ => Err(()),
		}
	}
}

#[derive(Debug)]
enum ControlMessage<'a> {
	Encrypted(EncryptedControlMessage),
	TerminationExtended,
	RumbleData,
	HdrMode,
	Ping,
	LossStats,
	FrameStats,
	InputData(&'a [u8]),
	RequestIdrFrame,
	InvalidateReferenceFrames {
		first: u32,
		last: u32,
	},
	StartB,
	/// The client decoded the LTR frame with this frame index.
	LtrFrameAck {
		frame: u32,
	},
	RumbleTriggers,
	SetMotionEvent,
	SetRgbLed,
	SetTriggerEffect,
	/// A message type stock Moonlight does not define: an extension, or one this host ignores.
	Extension {
		kind: u16,
		body: &'a [u8],
	},
}

impl<'a> ControlMessage<'a> {
	fn from_bytes(buffer: &'a [u8]) -> Result<Self, ()> {
		if buffer.len() < 4 {
			tracing::warn!(
				"Expected control message to have at least 4 bytes, got {}",
				buffer.len()
			);
			return Err(());
		}

		let length = u16::from_le_bytes(buffer[2..4].try_into().unwrap());
		if length as usize != buffer.len() - 4 {
			tracing::warn!(
				"Received incorrect packet length: expecting {length} bytes, but buffer says it should be {} bytes.",
				buffer.len() - 4
			);
			return Err(());
		}

		let kind = u16::from_le_bytes(buffer[..2].try_into().unwrap());
		let Ok(message_type) = ControlMessageType::try_from(kind) else {
			return Ok(Self::Extension {
				kind,
				body: &buffer[4..],
			});
		};
		match message_type {
			ControlMessageType::Encrypted => {
				if buffer.len() < MINIMUM_ENCRYPTED_LENGTH {
					tracing::warn!(
						"Expected encrypted control message of at least {MINIMUM_ENCRYPTED_LENGTH} bytes, got buffer of {} bytes.",
						buffer.len()
					);
					return Err(());
				}

				let length = u16::from_le_bytes(buffer[2..4].try_into().unwrap());
				if (length as usize) < MINIMUM_ENCRYPTED_LENGTH {
					tracing::warn!(
						"Expected encrypted control message of at least {MINIMUM_ENCRYPTED_LENGTH} bytes, got reported length of {length} bytes."
					);
					return Err(());
				}

				let sequence_number = u32::from_le_bytes(buffer[4..8].try_into().unwrap());
				Ok(Self::Encrypted(EncryptedControlMessage {
					length,
					sequence_number,
					tag: buffer[8..8 + ENCRYPTION_TAG_LENGTH]
						.try_into()
						.map_err(|e| tracing::warn!("Failed to get tag from encrypted control message: {e}"))?,
					payload: buffer[8 + ENCRYPTION_TAG_LENGTH..].to_vec(),
				}))
			},
			ControlMessageType::Ping => Ok(Self::Ping),
			ControlMessageType::TerminationExtended => Ok(Self::TerminationExtended),
			ControlMessageType::RumbleData => Ok(Self::RumbleData),
			ControlMessageType::LossStats => Ok(Self::LossStats),
			ControlMessageType::FrameStats => Ok(Self::FrameStats),
			ControlMessageType::InputData => {
				// Length of the input event, excluding the length itself.
				let Some(length) = buffer.get(4..8) else {
					tracing::warn!("Input event message of {} bytes is too short.", buffer.len());
					return Err(());
				};
				let length = u32::from_be_bytes(length.try_into().unwrap());
				if length as usize != buffer.len() - 8 {
					tracing::warn!(
						"Failed to interpret input event message: expected {length} bytes, but buffer has {} bytes left.",
						buffer.len() - 8
					);
					return Err(());
				}

				Ok(Self::InputData(&buffer[8..]))
			},
			ControlMessageType::InvalidateReferenceFrames => {
				// Body (after the 4-byte type/length header), little-endian:
				//   firstFrameIndex(4), reserved1(4), lastFrameIndex(4), reserved2[3](12)
				// The client asks the host to stop referencing frames in the
				// range [first, last]. If the body is malformed, invalidate from
				// frame 0 so the encoder safely falls back to a full IDR.
				let (first, last) = if buffer.len() >= 16 {
					(
						u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
						u32::from_le_bytes(buffer[12..16].try_into().unwrap()),
					)
				} else {
					(0, u32::MAX)
				};
				Ok(Self::InvalidateReferenceFrames { first, last })
			},
			ControlMessageType::RequestIdrFrame => Ok(Self::RequestIdrFrame),
			ControlMessageType::StartB => Ok(Self::StartB),
			ControlMessageType::LtrFrameAck => {
				// Body (after the 4-byte type/length header), little-endian: frameIndex(4) and
				// 4 reserved bytes. A short one is dropped: acknowledging the wrong frame would
				// make it the frame to recover from.
				let Some(frame) = buffer.get(4..8) else {
					tracing::debug!("LTR frame acknowledgement of {} bytes, dropped", buffer.len());
					return Err(());
				};
				Ok(Self::LtrFrameAck {
					frame: u32::from_le_bytes(frame.try_into().unwrap()),
				})
			},
			ControlMessageType::HdrMode => Ok(Self::HdrMode),
			ControlMessageType::RumbleTriggers => Ok(Self::RumbleTriggers),
			ControlMessageType::SetMotionEvent => Ok(Self::SetMotionEvent),
			ControlMessageType::SetRgbLed => Ok(Self::SetRgbLed),
			ControlMessageType::SetTriggerEffect => Ok(Self::SetTriggerEffect),
		}
	}
}

#[derive(Debug)]
struct EncryptedControlMessage {
	length: u16,
	sequence_number: u32,
	tag: [u8; 16],
	payload: Vec<u8>,
}

impl EncryptedControlMessage {
	fn as_bytes(&self) -> Vec<u8> {
		let mut buffer = Vec::with_capacity(self.length as usize);

		buffer.extend((ControlMessageType::Encrypted as u16).to_le_bytes());
		buffer.extend(self.length.to_le_bytes());
		buffer.extend(self.sequence_number.to_le_bytes());
		buffer.extend(self.tag);
		buffer.extend(&self.payload);

		buffer
	}
}

/// The nonce of the encrypted control message `sequence_number` from `origin` (`H` for the host,
/// `C` for the client).
fn control_nonce(sequence_number: u32, origin: u8) -> [u8; 12] {
	let mut nonce = [0u8; 12];
	nonce[0..4].copy_from_slice(&sequence_number.to_le_bytes());
	nonce[10] = origin;
	nonce[11] = b'C';
	nonce
}

/// Encrypts a control message with the session's AEAD: AES-128-GCM under the launch key, or
/// ChaCha20-Poly1305 for a client that picked it.
fn encode_control(keys: &SessionKeyData, sequence_number: u32, payload: &[u8]) -> Result<Vec<u8>, ()> {
	let Some(aead) = Aead::session(keys.ciphers.cipher, keys) else {
		tracing::warn!(
			"Key length has {} bytes, but expected {} bytes.",
			keys.remote_input_key.len(),
			16
		);
		return Err(());
	};

	let mut payload = payload.to_vec();
	let tag = aead
		.seal(&control_nonce(sequence_number, b'H'), b"", &mut payload)
		.ok_or_else(|| tracing::warn!("Failed to encrypt control data."))?;

	if payload.is_empty() {
		tracing::warn!("Failed to encrypt control data.");
		return Err(());
	}

	let message = EncryptedControlMessage {
		length: std::mem::size_of::<u32>() as u16 // Sequence number.
			 + ENCRYPTION_TAG_LENGTH as u16   // Tag.
			 + payload.len() as u16, // Payload.
		sequence_number,
		tag,
		payload,
	};

	Ok(message.as_bytes())
}

/// Open a control message of the client that has `keys`. `None` for one that is not sealed with
/// them: anybody on the network can send one, and every client seals its messages for the app
/// version in `/serverinfo`.
fn open_message(keys: &SessionKeyData, data: &[u8]) -> Option<Vec<u8>> {
	let Ok(ControlMessage::Encrypted(message)) = ControlMessage::from_bytes(data) else {
		tracing::debug!("Refusing a control message that is not encrypted.");
		return None;
	};
	let mut payload = message.payload;
	let nonce = control_nonce(message.sequence_number, b'C');
	let opened =
		Aead::session(keys.ciphers.cipher, keys).is_some_and(|aead| aead.open(&nonce, b"", &mut payload, &message.tag));
	if !opened {
		tracing::warn!("Failed to decrypt a control message ({:?}).", keys.ciphers.cipher);
		return None;
	}
	Some(payload)
}

/// Context passed to the control stream from Session.
#[derive(Clone)]
pub(crate) struct ControlStreamContext {
	pub keys_rx: SessionKeysReceiver,
	pub hdr: bool,
	/// The client asked for capture times, so it sends capture clock probes.
	pub capture_timing: bool,
	/// The state of the app's start, for a client that covers the stream until the window is up.
	pub launch_curtain: Arc<launch_curtain::LaunchCurtain>,
	/// The luminance of the client's display at launch, as it measured it.
	pub display_luminance: Option<ferriscope::DisplayLuminance>,
	/// The file system of the app's sandbox.
	pub sandbox_root: Option<std::path::PathBuf>,
	/// USB forwarding.
	pub usb: Option<Arc<crate::usb::UsbHost>>,
}

impl ControlStreamContext {
	/// Create a `ControlStreamContext` from a session context and the *effective*
	/// HDR flag reported by the compositor after launch.
	///
	/// `hdr_effective` may differ from `ctx.hdr` when the client requested HDR but
	/// the GPU does not support an HDR-capable DMA-BUF format (compositor falls back
	/// to SDR and reports `hdr = false` in `CompositorReady`).
	pub fn new(ctx: &SessionContext, hdr_effective: bool, capture_timing: bool) -> Self {
		Self {
			keys_rx: ctx.keys.clone_rx().expect("session keys not initialized"),
			hdr: hdr_effective,
			capture_timing,
			launch_curtain: Arc::new(launch_curtain::LaunchCurtain::new(
				ctx.extensions.launch_curtain,
				std::time::Instant::now(),
			)),
			display_luminance: ctx
				.extensions
				.hdr_calibration
				.map(|calibration| calibration.display_luminance()),
			sandbox_root: None,
			usb: None,
		}
	}
}

pub(crate) struct ControlStream {
	stop: ShutdownManager<SessionShutdownReason>,
	input_handler: Arc<InputHandler>,
	commands: Vec<crate::server_commands::ServerCommand>,
	/// Whether the device that plays may pause the game.
	quick_suspend: bool,
	host: Host,
}

impl ControlStream {
	pub fn new(
		config: ControlStreamConfig,
		address: String,
		compositor_input: CompositorInput,
		device_tag: String,
		input_permissions: Arc<std::sync::atomic::AtomicU32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		prepared_controllers: Vec<crate::extensions::PreparedController>,
	) -> Result<Self, ()> {
		let input_handler = Arc::new(InputHandler::new(
			compositor_input,
			stop_session_manager.clone(),
			config.gamepad.clone(),
			device_tag,
			input_permissions,
			prepared_controllers,
		)?);

		let socket_address = SocketAddr::new(
			address
				.parse()
				.map_err(|e| tracing::warn!("Failed to parse address ({}): {e}", address))?,
			config.port,
		);

		let host_config = HostConfig {
			peer_count: 128,
			channel_limit: 0x30,
			// Roaming and direct input datagrams share the port with ENet.
			intercept: Some(|datagram| roaming::is_roaming(datagram) || repeat_input::is_direct_input(datagram)),
			..Default::default()
		};

		let host =
			Host::bind(socket_address, host_config).map_err(|e| tracing::error!("Failed to create enet host: {e}"))?;

		tracing::debug!("Listening for control messages on {:?}", socket_address);

		Ok(Self {
			stop: stop_session_manager,
			input_handler,
			host,
			commands: config.commands,
			quick_suspend: config.quick_suspend,
		})
	}

	/// The session's input handler, which a browser uses too.
	pub fn input_handler(&self) -> Arc<InputHandler> {
		self.input_handler.clone()
	}

	/// `kick` ends the stream of the connected Moonlight client (a browser took over).
	#[allow(clippy::too_many_arguments)]
	pub fn start(
		self,
		stream_timeout: u64,
		owner_away: u64,
		context: ControlStreamContext,
		video_handle: VideoStreamHandle,
		audio_trigger: StartSignal,
		hdr_metadata_rx: watch::Receiver<HdrModeState>,
		keepalive: KeepAlive,
		kick: Arc<AtomicBool>,
		guest_links: GuestLinks,
		quick_suspend: Arc<crate::session::quick_suspend::QuickSuspend>,
		dvr: Option<Arc<crate::dvr::Dvr>>,
	) {
		let Self {
			stop: stop_session_manager,
			input_handler,
			host,
			commands,
			quick_suspend: quick_suspend_on,
		} = self;
		let quick_suspend = quick_suspend_on.then_some(quick_suspend);

		tokio::spawn(async move {
			run_control_loop(
				stream_timeout,
				owner_away,
				host,
				video_handle,
				audio_trigger,
				context,
				input_handler,
				stop_session_manager,
				hdr_metadata_rx,
				keepalive,
				kick,
				guest_links,
				commands,
				quick_suspend,
				dvr,
			)
			.await;
		});
	}
}

/// Build the payload for an HDR mode control message (type 0x010e).
///
/// Format matches Sunshine's `control_hdr_mode_t`:
/// - u16 LE: message type (0x010e)
/// - u16 LE: payload length (1 + 30 = 31 bytes for metadata)
/// - u8: enabled (1 = HDR on, 0 = HDR off)
/// - SS_HDR_METADATA: 30 bytes (15 x u16 LE fields: display primaries,
///   white point, luminance, content light levels, padding). Populated
///   from the provided metadata, or zeroed when `metadata` is `None`.
fn build_hdr_mode_payload(enabled: bool, metadata: Option<&HdrMetadata>) -> Vec<u8> {
	let metadata_size = 30u16; // SS_HDR_METADATA: 15 x u16 fields
	let payload_len = 1 + metadata_size; // enabled byte + metadata
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::HdrMode as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.push(if enabled { 1 } else { 0 });

	if let Some(m) = metadata {
		// Display primaries (RGB order).
		for &(x, y) in &m.display_primaries {
			buf.extend(x.to_le_bytes());
			buf.extend(y.to_le_bytes());
		}
		// White point.
		buf.extend(m.white_point.0.to_le_bytes());
		buf.extend(m.white_point.1.to_le_bytes());
		// Max display luminance (convert from 0.0001 cd/m² to nits).
		buf.extend(((m.max_luminance / 10000).min(u16::MAX as u32) as u16).to_le_bytes());
		// Min display luminance (0.0001 cd/m² maps to 1/10000th nit).
		buf.extend((m.min_luminance.min(u16::MAX as u32) as u16).to_le_bytes());
		// Content light levels (direct copy, already in nits).
		buf.extend(m.max_cll.to_le_bytes());
		buf.extend(m.max_fall.to_le_bytes());
		// maxFullFrameLuminance (not available from Wayland protocol).
		buf.extend(0u16.to_le_bytes());
		// Padding.
		buf.extend([0u8; 4]);
	} else {
		buf.extend(std::iter::repeat_n(0u8, metadata_size as usize));
	}

	buf
}

/// Build the payload for a termination extended control message.
///
/// The encrypted protocol uses V2 framing: `type(u16 LE) + length(u16 LE) + data`.
/// The client strips the length field after decryption (V2 → V1 conversion) and
/// then reads a 4-byte big-endian error code. Known NVST_DISCONN values are mapped
/// to client-side error constants (e.g. `0x80030023` → graceful termination).
fn build_termination_payload(error_code: u32) -> Vec<u8> {
	let payload_len = 4u16; // 4 bytes for error code.
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::TerminationExtended as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.extend(error_code.to_be_bytes());
	buf
}

/// What a guest's message did.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GuestEvent {
	/// The guest started its streams.
	Started,
	/// The guest's input events, for its input handler.
	Input(Vec<Vec<u8>>),
	/// A message about the sound of its pads: the type and the body.
	PadSound(u16, Vec<u8>),
	Other,
}

/// Handle a message of a guest: the parts that drive its own streams.
fn guest_message(guest: &mut ConnectedGuest, data: &[u8]) -> GuestEvent {
	let Some(opened) = open_message(&guest.link.keys_rx.borrow(), data) else {
		return GuestEvent::Other;
	};
	let Ok(message) = ControlMessage::from_bytes(&opened) else {
		return GuestEvent::Other;
	};
	guest.last_seen = std::time::Instant::now();
	let video = &guest.link.video;
	match message {
		ControlMessage::RequestIdrFrame => video.request_idr_frame(),
		ControlMessage::InvalidateReferenceFrames { first, last } => video.invalidate_reference_frames(first, last),
		ControlMessage::LtrFrameAck { frame } => video.acknowledge_reference_frame(frame),
		ControlMessage::StartB if !guest.started => {
			guest.started = true;
			// A device without picture and sound only pings their ports.
			if guest.link.media == guests::GuestMedia::Full {
				video.trigger();
				guest.link.audio_start.trigger();
				tracing::info!("Guest {} started its streams.", guest.link.name);
			} else {
				tracing::info!("Guest {} started, {:?}.", guest.link.name, guest.link.media);
			}
			return GuestEvent::Started;
		},
		ControlMessage::InputData(event) => return GuestEvent::Input(vec![event.to_vec()]),
		ControlMessage::Extension {
			kind: kind @ (pad_sound::MICROPHONE_MESSAGE | pad_sound::AUDIO_CONTROL_MESSAGE),
			body,
		} => return GuestEvent::PadSound(kind, body.to_vec()),
		ControlMessage::Extension {
			kind: repeat_input::INPUT_REPEAT_MESSAGE,
			body,
		} => return GuestEvent::Input(guest.repeat_input.message(body)),
		ControlMessage::Extension {
			kind: screen_change::SCREEN_CHANGE_MESSAGE,
			body,
		} => {
			if let Some(answer) = screen_change::answer(body, None) {
				let _ = guest.feedback_tx.try_send(FeedbackCommand::Extension {
					kind: screen_change::SCREEN_CHANGE_MESSAGE,
					body: answer.to_vec(),
				});
			}
		},
		ControlMessage::Extension {
			kind: crate::usb::message::MESSAGE,
			body,
		} => {
			if let Some(body) = crate::usb::guest_answer(body) {
				let _ = guest.feedback_tx.try_send(FeedbackCommand::Extension {
					kind: crate::usb::message::MESSAGE,
					body,
				});
			}
		},
		ControlMessage::Extension {
			kind: PIPELINE_RATES_MESSAGE,
			body,
		} => {
			if let Ok(interval) = pipeline_rates::parse_request(body) {
				guest.pipeline_rates =
					interval.map(|interval| RateReports::new(interval, video.counters(), std::time::Instant::now()));
			}
		},
		ControlMessage::Extension {
			kind: HOST_TIMING_MESSAGE,
			body,
		} => {
			if let Some(request) = host_timing::Request::parse(body) {
				video.timing().request(request);
			}
		},
		ControlMessage::Extension {
			kind: CLOCK_SYNC_MESSAGE,
			body,
		} => {
			if let Some(body) = video.timing().clock_reply(body, std::time::Instant::now()) {
				let _ = guest.feedback_tx.try_send(FeedbackCommand::Extension {
					kind: CLOCK_SYNC_MESSAGE,
					body,
				});
			}
		},
		ControlMessage::Extension { kind, body } => {
			guest.rate.handle(kind, body);
		},
		_ => {},
	}
	GuestEvent::Other
}

/// End a guest's streams, and tell its device the stream ended without an error.
fn end_guest(host: &mut Host, peer_id: tokio_enet::PeerId, guest: ConnectedGuest, reason: SessionShutdownReason) {
	let key = guest.link.keys_rx.borrow().clone();
	send_to_peer(
		host,
		peer_id,
		&key,
		guest.sequence_number,
		&build_termination_payload(0x80030023),
		"guest termination",
	);
	guest.link.end(reason);
	if let Some(peer) = host.peer_mut(peer_id) {
		peer.disconnect_later(0);
	}
}

/// Send an encrypted control packet to the connected peer if it exists and is connected.
fn send_to_peer(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	key: &SessionKeyData,
	sequence_number: u32,
	payload: &[u8],
	label: &str,
) {
	send_to_peer_as(
		host,
		peer_id,
		key,
		sequence_number,
		payload,
		label,
		PacketMode::ReliableSequenced,
	);
}

/// Like [`send_to_peer`], in the given mode.
fn send_to_peer_as(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	key: &SessionKeyData,
	sequence_number: u32,
	payload: &[u8],
	label: &str,
	mode: PacketMode,
) {
	if let Ok(packet) = encode_control(key, sequence_number, payload)
		&& let Some(peer) = host.peer_mut(peer_id)
		&& peer.state() == PeerState::Connected
	{
		let _ = peer
			.send(0, Packet::new(packet.as_slice(), mode))
			.map_err(|e| tracing::warn!("Failed to send {label} to peer: {e}"));
	}
}

/// Send a cursor message, then advance `sequence_number`.
fn send_cursor(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	key: &SessionKeyData,
	sequence_number: &mut u32,
	message: &cursor::Message,
) {
	let payload = FeedbackCommand::Extension {
		kind: message.kind,
		body: message.body.clone(),
	}
	.as_packet();
	let mode = if message.reliable {
		PacketMode::ReliableSequenced
	} else {
		PacketMode::Unsequenced
	};
	send_to_peer_as(host, peer_id, key, *sequence_number, &payload, "cursor", mode);
	*sequence_number += 1;
}

/// Build and send an HDR mode control message, then advance `sequence_number`.
fn send_hdr_state(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	state: &HdrModeState,
	fallback: HdrMetadata,
	key: &SessionKeyData,
	sequence_number: &mut u32,
	label: &str,
) {
	let metadata = if state.enabled {
		Some(state.metadata.unwrap_or(fallback))
	} else {
		None
	};
	let payload = build_hdr_mode_payload(state.enabled, metadata.as_ref());
	send_to_peer(host, peer_id, key, *sequence_number, &payload, label);
	*sequence_number += 1;
	tracing::debug!("Sent HDR mode ({label}) to client: enabled={}", state.enabled);
}

/// The owner's device connected its control stream.
fn owner_connected(
	repeat_input: &mut repeat_input::RepeatInput,
	usb: Option<&mut crate::usb::UsbStream>,
	guest_links: &GuestLinks,
	video: &VideoStreamHandle,
) {
	repeat_input.connected();
	if let Some(usb) = usb {
		usb.reconnected();
	}
	guest_links.set_owner_connected(true);
	video.set_away(false);
}

#[allow(clippy::too_many_arguments)]
async fn run_control_loop(
	stream_timeout: u64,
	owner_away: u64,
	mut host: Host,
	video_handle: VideoStreamHandle,
	audio_trigger: StartSignal,
	context: ControlStreamContext,
	input_handler: Arc<InputHandler>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	mut hdr_metadata_rx: watch::Receiver<HdrModeState>,
	keepalive: KeepAlive,
	kick: Arc<AtomicBool>,
	guest_links: GuestLinks,
	commands: Vec<crate::server_commands::ServerCommand>,
	quick_suspend: Option<Arc<crate::session::quick_suspend::QuickSuspend>>,
	dvr: Option<Arc<crate::dvr::Dvr>>,
) {
	// Stream DVR: its state goes to the client when it changes.
	let mut dvr_changes = dvr.as_ref().map(|dvr| dvr.subscribe());
	// Pauses of the game another device caused, for this device.
	let mut suspend_changes = quick_suspend.as_ref().map(|quick_suspend| quick_suspend.changes());
	// Trigger session shutdown when the control stream stops.
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::ControlStreamStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	keepalive.touch();
	let timeout = Duration::from_secs(stream_timeout);
	let owner_away = Duration::from_secs(owner_away);
	// When a guest was connected last.
	let mut guest_seen: Option<Instant> = None;

	// When a pad's sound was sent last.
	let mut pad_sound_at: Option<Instant> = None;

	// Create a channel over which we can receive feedback messages to send to the connected client.
	let (feedback_tx, mut feedback_rx) = mpsc::channel::<FeedbackCommand>(64);
	// The client's USB devices, which go with this stream.
	let mut usb = (context.usb.as_ref()).map(|usb| usb.stream(input_handler.device_tag(), feedback_tx.clone()));
	let mut extensions = extension::Extensions::new(
		feedback_tx.clone(),
		video_handle.clone(),
		input_handler.compositor().clone(),
		input_handler.permissions(),
		context.hdr.then_some(context.display_luminance),
		commands,
	);
	// What the session's apps copy, for clipboard sync.
	let mut copies = input_handler.compositor().copies();
	// The cursor, for a client that draws it.
	let mut cursor_updates = input_handler.compositor().cursor_updates();
	// The apps' focused text field, for a client that shows its own keyboard.
	let mut text_fields = input_handler.compositor().text_fields();
	let mut wayland_field = TextFieldChange::Lowered;
	// The same for X11 apps, while the client wants to know.
	let mut focus_watch: Option<FocusWatch> = None;

	// Sequence number of feedback messages.
	let mut sequence_number = 0u32;

	// Moves the session when the client's address changes.
	let mut roaming = roaming::Roaming::new();
	// Input that the client repeats until it is confirmed.
	let mut repeat_input = repeat_input::RepeatInput::default();
	let mut send_hdr_mode = false;
	// The answer to a clock probe, sent after the event is handled.
	let mut clock_reply = None;
	let mut audio_triggered = false;
	let app_focused = input_handler.compositor().app_focused();
	// Track which peer slot the client is connected to.
	let mut connected_peer: Option<tokio_enet::PeerId> = None;
	// Peers that connected without connect data. Anybody can, so the client takes its place only
	// once a message of it opens with its key.
	let mut unproven: HashSet<tokio_enet::PeerId> = HashSet::new();
	// The guests' peers.
	let mut guests = ConnectedGuests::new();
	// Bitrates asked for over HTTP (`/bitrate`), and the bitrate `/serverinfo` shows.
	let http_bitrate = video_handle.http_bitrate().clone();
	let mut bitrate_requests = http_bitrate.take_requests();

	while !stop_session_manager.is_shutdown_triggered() {
		// Stop when nobody streams any more, or the owner's device stayed away too long.
		if !guests.is_empty() {
			guest_seen = Some(Instant::now());
		}
		let guests_quiet = guest_seen.map_or(Duration::MAX, |seen| seen.elapsed());
		match guests::alone(keepalive.elapsed(), guests_quiet, timeout, owner_away) {
			Some(guests::Alone::NoClient) => {
				tracing::info!("Stopping because no client was connected for {stream_timeout} seconds.");
				break;
			},
			Some(guests::Alone::OwnerAway) => {
				tracing::info!(
					"Stopping because the owner's device was away for {} seconds while guests streamed.",
					owner_away.as_secs()
				);
				break;
			},
			None => {},
		}

		// A guest that went silent, or whose streams stopped, leaves.
		for peer_id in guests::silent(&guests, timeout) {
			if let Some(guest) = guests.remove(&peer_id) {
				tracing::info!(
					"Guest {} left: no word for {stream_timeout} seconds, or its streams stopped.",
					guest.link.name
				);
				end_guest(&mut host, peer_id, guest, SessionShutdownReason::GuestLeft);
			}
		}

		// A browser took over: end the Moonlight client's stream, as a server shutdown would.
		if kick.swap(false, Ordering::Relaxed)
			&& let Some(peer_id) = connected_peer.take()
		{
			tracing::info!("A browser took over the session; ending the Moonlight client's stream.");
			guest_links.set_owner_connected(false);
			// The cursor and the frame timing go back to the session, for the browser.
			extensions.client_left();
			let key = context.keys_rx.borrow().clone();
			send_to_peer(
				&mut host,
				peer_id,
				&key,
				sequence_number,
				&build_termination_payload(0x80030023),
				"termination",
			);
			sequence_number += 1;
		}

		// Bitrates asked for over HTTP.
		if let Some(requests) = bitrate_requests.as_mut() {
			while let Ok(request) = requests.try_recv() {
				extensions.http_bitrate(request);
			}
		}
		let (launch_kbps, stream_kbps) = extensions.bitrates();
		http_bitrate.set(launch_kbps, stream_kbps);

		// The apps' copies, for a client that syncs the clipboard.
		loop {
			match copies.try_recv() {
				Ok(copy) => {
					if let Some(command) = extensions.copied(&copy) {
						let _ = feedback_tx.try_send(command);
					}
				},
				Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
				Err(_) => break,
			}
		}

		// The apps' text fields, for a client that asked for their notices. Only the newest state
		// goes, so a move from one field to the next keeps the client's keyboard up, and changes
		// lost to a lag cannot leave it in a stale state.
		let mut field = None;
		loop {
			match text_fields.try_recv() {
				Ok(change) => field = Some(change),
				Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
				Err(_) => break,
			}
		}
		if !extensions.wants_text_fields() {
			focus_watch = None;
		} else if focus_watch.is_none() {
			focus_watch = context.sandbox_root.clone().map(FocusWatch::new);
			wayland_field = TextFieldChange::Lowered;
		}
		let x11_changed = focus_watch
			.as_ref()
			.is_some_and(|watch| watch.changes.has_changed().unwrap_or(false));
		if field.is_some() || x11_changed {
			wayland_field = field.unwrap_or(wayland_field);
			let x11_field = focus_watch.as_mut().map(|watch| *watch.changes.borrow_and_update());
			// The compositor knows more about a field than the accessibility bus, but some apps
			// (GTK 3) do not tell it that a field is for a password.
			let change = match (wayland_field, x11_field) {
				(TextFieldChange::Lowered, Some(x11_field)) => x11_field,
				(_, Some(TextFieldChange::Raised(x11_field))) if x11_field.sensitive => {
					TextFieldChange::Raised(x11_field)
				},
				_ => wayland_field,
			};
			if let Some(command) = extensions.text_field(&change) {
				let _ = feedback_tx.try_send(command);
			}
		}

		// The cursor's changes, for a client that draws it. Only the newest position goes.
		let mut position = None;
		loop {
			let update = match cursor_updates.try_recv() {
				Ok(update) => update,
				Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
					// Changes were lost: ask for the whole state again.
					if extensions.cursor_active() {
						input_handler.compositor().set_cursor_separate(true);
					}
					continue;
				},
				Err(_) => break,
			};
			if matches!(update, ferriscope::CursorUpdate::Position { .. }) {
				position = Some(update);
				continue;
			}
			// A position before a change of look goes first.
			for update in position.take().into_iter().chain([update]) {
				let messages = extensions.cursor(&update);
				if let Some(peer_id) = connected_peer {
					let key = context.keys_rx.borrow().clone();
					for message in &messages {
						send_cursor(&mut host, peer_id, &key, &mut sequence_number, message);
					}
				}
			}
		}
		if let Some(update) = position {
			let messages = extensions.cursor(&update);
			if let Some(peer_id) = connected_peer {
				let key = context.keys_rx.borrow().clone();
				for message in &messages {
					send_cursor(&mut host, peer_id, &key, &mut sequence_number, message);
				}
			}
		}

		if connected_peer.is_some()
			&& let Some(command) = extensions.due(std::time::Instant::now())
		{
			let _ = feedback_tx.try_send(command);
		}
		if connected_peer.is_some()
			&& let Some(body) = context
				.launch_curtain
				.poll(*app_focused.borrow(), std::time::Instant::now())
		{
			tracing::debug!("Sending the launch curtain's state, phase {}.", body[1]);
			let _ = feedback_tx.try_send(FeedbackCommand::Extension {
				kind: launch_curtain::LAUNCH_CURTAIN_MESSAGE,
				body,
			});
		}

		// A change of the DVR (a clip or recording from here or from the native API).
		if let (Some(dvr), Some(changes)) = (dvr.as_ref(), dvr_changes.as_mut())
			&& changes.has_changed().unwrap_or(false)
		{
			changes.borrow_and_update();
			let _ = feedback_tx.try_send(FeedbackCommand::Extension {
				kind: crate::dvr::message::MESSAGE,
				body: crate::dvr::message::state(0, &dvr.status()),
			});
		}

		// A pause or resume from another device (the native API).
		if let (Some(quick_suspend), Some(changes)) = (quick_suspend.as_ref(), suspend_changes.as_mut())
			&& changes.has_changed().unwrap_or(false)
		{
			changes.borrow_and_update();
			let _ = feedback_tx.try_send(FeedbackCommand::Extension {
				kind: crate::session::quick_suspend::MESSAGE,
				body: quick_suspend.status().encode(0),
			});
		}

		// The guests' feedback goes to each guest, with its keys.
		for (peer_id, guest) in guests.iter_mut() {
			guest.rate.poll_http();
			let now = std::time::Instant::now();
			let video = &guest.link.video;
			if let Some(report) = guest
				.pipeline_rates
				.as_mut()
				.and_then(|reports| reports.poll(video.counters(), now))
			{
				let _ = guest.feedback_tx.try_send(FeedbackCommand::Extension {
					kind: PIPELINE_RATES_MESSAGE,
					body: report.to_vec(),
				});
			}
			if let Some(body) = video.timing().report(now) {
				let _ = guest.feedback_tx.try_send(FeedbackCommand::Extension {
					kind: HOST_TIMING_MESSAGE,
					body,
				});
			}
			while let Ok(command) = guest.feedback_rx.try_recv() {
				if command.is_sound() {
					pad_sound_at = Some(Instant::now());
				}
				let key = guest.link.keys_rx.borrow().clone();
				send_to_peer_as(
					&mut host,
					*peer_id,
					&key,
					guest.sequence_number,
					&command.as_packet(),
					"guest feedback",
					command.mode(),
				);
				guest.sequence_number += 1;
			}
		}

		// Send the feedback messages that are waiting. Without a client they are dropped.
		while let Ok(command) = feedback_rx.try_recv() {
			if command.is_sound() {
				pad_sound_at = Some(Instant::now());
			}
			let Some(peer_id) = connected_peer else {
				continue;
			};
			tracing::trace!("Sending control feedback command: {command:?}");
			let payload = command.as_packet();
			let key = context.keys_rx.borrow().clone();
			let mode = command.mode();
			send_to_peer_as(&mut host, peer_id, &key, sequence_number, &payload, "feedback", mode);
			sequence_number += 1;
		}

		// Wake up for a confirmation of repeated input that is due before.
		let confirm_at = guests
			.values()
			.filter_map(|guest| guest.repeat_input.confirm_at())
			.chain(connected_peer.and_then(|_| repeat_input.confirm_at()))
			.min();
		let wait = confirm_at.map_or(Duration::MAX, |at| {
			at.saturating_duration_since(std::time::Instant::now())
		});
		// A pad's sound comes every 5 ms, and must not wait here.
		let sound = pad_sound_at.is_some_and(|at| at.elapsed() < Duration::from_millis(200));
		let idle = Duration::from_millis(if sound { 2 } else { 10 });
		match host
			.service(wait.min(idle))
			.await
			.map_err(|e| tracing::error!("Failure in enet host: {e}"))
		{
			Ok(Some(Event::Connect { peer_id, data })) => {
				let ids = context.keys_rx.borrow().ids;
				tracing::debug!(
					"Control connect with data {data} (this client's: {}).",
					ids.connect_data
				);
				match ids.connect(data) {
					Connect::Legacy if connected_peer.is_some() && !guests.is_empty() => {
						// A client without IDs beside a guest: it cannot be told from a guest, so it
						// does not replace the owner.
						tracing::info!("Refusing a control connection without IDs while a guest streams.");
						host.disconnect_now(peer_id, 0);
					},
					Connect::Legacy => {
						unproven.insert(peer_id);
					},
					Connect::Ours => {
						connected_peer = Some(peer_id);
						owner_connected(&mut repeat_input, usb.as_mut(), &guest_links, &video_handle);
					},
					Connect::Other => match guest_links.find(data) {
						Some(link) => {
							tracing::info!("Guest {} connected to the control stream.", link.name);
							guests.insert(peer_id, ConnectedGuest::new(link));
						},
						None => {
							// A client from an earlier connection: the session is another client's now.
							tracing::info!("Refusing a control connection for another client.");
							host.disconnect_now(peer_id, 0);
						},
					},
				}
			},
			Ok(Some(Event::Disconnect { peer_id, .. })) => {
				unproven.remove(&peer_id);
				if let Some(guest) = guests.remove(&peer_id) {
					tracing::info!("Guest {} disconnected.", guest.link.name);
					guest.link.end(SessionShutdownReason::GuestLeft);
				} else if connected_peer == Some(peer_id) {
					connected_peer = None;
					guest_links.set_owner_connected(false);
					video_handle.set_away(true);
					extensions.client_left();
				}
			},
			Ok(Some(Event::Intercepted { data, .. })) if repeat_input::is_direct_input(&data) => {
				let now = std::time::Instant::now();
				let launch_key = context.keys_rx.borrow().remote_input_key.clone();
				if repeat_input.is_from(&launch_key, &data) {
					if connected_peer.is_some() {
						for event in repeat_input.datagram(&launch_key, &data, now) {
							let _ = input_handler.handle_raw_input(&event, feedback_tx.clone()).await;
						}
					}
				} else {
					for guest in guests.values_mut() {
						let launch_key = guest.link.keys_rx.borrow().remote_input_key.clone();
						if !guest.repeat_input.is_from(&launch_key, &data) {
							continue;
						}
						for event in guest.repeat_input.datagram(&launch_key, &data, now) {
							let _ = guest
								.link
								.input
								.handle_raw_input(&event, guest.feedback_tx.clone())
								.await;
						}
						break;
					}
				}
			},
			Ok(Some(Event::Intercepted { address, data })) => {
				let current = connected_peer.and_then(|peer_id| Some((peer_id, host.peer(peer_id)?.address())));
				let launch_key = context.keys_rx.borrow().remote_input_key.clone();
				match roaming.handle(
					&launch_key,
					&data,
					address,
					current.map(|(_, address)| address),
					std::time::Instant::now(),
				) {
					Some(roaming::Action::Reply(answer)) => {
						let _ = host.send_to(&answer, address).await;
					},
					Some(roaming::Action::Move(answer)) => {
						if let Some((peer_id, old)) = current {
							host.set_peer_address(peer_id, address);
							tracing::info!("client roamed {old} -> {address}");
							let _ = host.send_to(&answer, address).await;
							// Media follows the client's next pings; its first frame there is a
							// key frame.
							video_handle.request_idr_frame();
						}
					},
					None => {},
				}
			},
			Ok(Some(Event::Receive {
				peer_id, ref packet, ..
			})) => {
				if let Some(guest) = guests.get_mut(&peer_id) {
					let event = guest_message(guest, packet.data());
					if let GuestEvent::Input(events) = event {
						for event in events {
							let _ = guest
								.link
								.input
								.handle_raw_input(&event, guest.feedback_tx.clone())
								.await;
						}
					} else if let GuestEvent::PadSound(kind, body) = event {
						let feedback_tx = guest.feedback_tx.clone();
						guest.link.input.handle_pad_sound(kind, &body, feedback_tx).await;
					} else if event == GuestEvent::Started && context.hdr {
						// The guest's stream has the session's HDR mode, and the metadata its
						// encoder found.
						let state = match guest.hdr_mode.as_mut() {
							Some(hdr_mode) => hdr_mode.borrow_and_update().clone(),
							None => hdr_metadata_rx.borrow().clone(),
						};
						let key = guest.link.keys_rx.borrow().clone();
						send_hdr_state(
							&mut host,
							peer_id,
							&state,
							extensions.hdr_fallback(),
							&key,
							&mut guest.sequence_number,
							"guest initial",
						);
					}
					continue;
				}
				let Some(opened) = open_message(&context.keys_rx.borrow(), packet.data()) else {
					continue;
				};
				if unproven.remove(&peer_id) {
					connected_peer = Some(peer_id);
					owner_connected(&mut repeat_input, usb.as_mut(), &guest_links, &video_handle);
				}
				let Ok(control_message) = ControlMessage::from_bytes(&opened) else {
					continue;
				};
				tracing::trace!("Received control message: {control_message:?}");

				match control_message {
					ControlMessage::RequestIdrFrame => {
						video_handle.request_idr_frame();
					},
					ControlMessage::InvalidateReferenceFrames { first, last } => {
						video_handle.invalidate_reference_frames(first, last);
					},
					ControlMessage::LtrFrameAck { frame } => {
						video_handle.acknowledge_reference_frame(frame);
					},
					ControlMessage::StartB => {
						video_handle.trigger();
						if !audio_triggered {
							audio_trigger.trigger();
							audio_triggered = true;
						}
						send_hdr_mode = context.hdr;
					},
					ControlMessage::Ping => {
						keepalive.touch();
					},
					ControlMessage::InputData(event) => {
						let _ = input_handler.handle_raw_input(event, feedback_tx.clone()).await;
					},
					ControlMessage::Extension {
						kind: crate::usb::message::MESSAGE,
						body,
					} if usb.is_some() => {
						if let Some(usb) = &usb {
							usb.message(body, input_handler.may_send_all_input());
						}
					},
					ControlMessage::Extension {
						kind: kind @ (pad_sound::MICROPHONE_MESSAGE | pad_sound::AUDIO_CONTROL_MESSAGE),
						body,
					} => {
						input_handler.handle_pad_sound(kind, body, feedback_tx.clone()).await;
					},
					// A message of a connection the client left would count for the one it has now.
					ControlMessage::Extension {
						kind: repeat_input::INPUT_REPEAT_MESSAGE,
						body,
					} if connected_peer == Some(peer_id) => {
						for event in repeat_input.message(body) {
							let _ = input_handler.handle_raw_input(&event, feedback_tx.clone()).await;
						}
					},
					ControlMessage::HdrMode => {
						tracing::info!("Received HdrMode toggle from client");
					},
					ControlMessage::Extension {
						kind: capture_timing::CLOCK_REQUEST_MESSAGE,
						body,
					} if context.capture_timing => {
						let reply = capture_timing::clock_reply(body, std::time::Instant::now());
						clock_reply = reply.map(|reply| (capture_timing::CLOCK_REPLY_MESSAGE, reply.to_vec()));
					},
					ControlMessage::Extension {
						kind: CLOCK_SYNC_MESSAGE,
						body,
					} => {
						let reply = video_handle.timing().clock_reply(body, std::time::Instant::now());
						clock_reply = reply.map(|reply| (CLOCK_SYNC_MESSAGE, reply));
					},
					ControlMessage::Extension {
						kind: crate::dvr::message::MESSAGE,
						body,
					} if dvr.is_some() => {
						use crate::dvr::message::{self, Op, Request};
						if let Some(request) = Request::parse(body) {
							// A clip takes a while: its answer comes from its own task.
							let dvr = dvr.clone().expect("checked");
							let answers = feedback_tx.clone();
							tokio::spawn(async move {
								let body = match request.op {
									Op::Query => message::state(request.id, &dvr.status()),
									Op::StartRecord => match dvr.start_recording() {
										Ok(()) => message::state(request.id, &dvr.status()),
										Err(reason) => message::clip(request.id, &Err(reason)),
									},
									Op::SaveClip => {
										let seconds = (request.seconds > 0).then_some(u32::from(request.seconds));
										message::clip(request.id, &dvr.save_clip(seconds).await)
									},
									Op::StopRecord => message::clip(request.id, &dvr.stop_recording().await),
								};
								let _ = answers
									.send(FeedbackCommand::Extension {
										kind: message::MESSAGE,
										body,
									})
									.await;
							});
						}
					},
					ControlMessage::Extension {
						kind: crate::session::quick_suspend::MESSAGE,
						body,
					} if quick_suspend.is_some() => {
						use crate::session::quick_suspend::{Op, Reason, Request, Status};
						let quick_suspend = quick_suspend.as_ref().expect("checked");
						if let Some(request) = Request::parse(body) {
							let status = match request.op {
								Op::Query => quick_suspend.status(),
								Op::Suspend if !guests.is_empty() => Status::refused(Reason::GuestsActive),
								Op::Suspend => quick_suspend.suspend(None),
								Op::Resume => quick_suspend.resume("The device that plays"),
							};
							// Its own change is answered here, not sent again.
							if let Some(changes) = suspend_changes.as_mut() {
								changes.borrow_and_update();
							}
							let _ = feedback_tx.try_send(FeedbackCommand::Extension {
								kind: crate::session::quick_suspend::MESSAGE,
								body: status.encode(request.id),
							});
						}
					},
					ControlMessage::Extension { kind, body } => {
						extensions.handle(kind, body);
					},
					skipped_message => {
						tracing::trace!("Skipped control message: {skipped_message:?}");
					},
				};
			},
			Ok(None) => (),
			Err(_) => break,
		}

		// The client repeats its input until it hears that it arrived.
		let now = std::time::Instant::now();
		let confirmation = |body| {
			FeedbackCommand::Extension {
				kind: repeat_input::INPUT_REPEAT_MESSAGE,
				body,
			}
			.as_packet()
		};
		if let Some(peer_id) = connected_peer
			&& let Some(body) = repeat_input.confirmation(now)
		{
			let key = context.keys_rx.borrow().clone();
			send_to_peer_as(
				&mut host,
				peer_id,
				&key,
				sequence_number,
				&confirmation(body),
				"input confirmation",
				PacketMode::Unsequenced,
			);
			sequence_number += 1;
		}
		for (peer_id, guest) in guests.iter_mut() {
			if let Some(body) = guest.repeat_input.confirmation(now) {
				let key = guest.link.keys_rx.borrow().clone();
				send_to_peer_as(
					&mut host,
					*peer_id,
					&key,
					guest.sequence_number,
					&confirmation(body),
					"guest input confirmation",
					PacketMode::Unsequenced,
				);
				guest.sequence_number += 1;
			}
		}

		if let Some((kind, body)) = clock_reply.take()
			&& let Some(peer_id) = connected_peer
		{
			let payload = FeedbackCommand::Extension { kind, body }.as_packet();
			let key = context.keys_rx.borrow().clone();
			send_to_peer_as(
				&mut host,
				peer_id,
				&key,
				sequence_number,
				&payload,
				"capture clock",
				PacketMode::Unsequenced,
			);
			sequence_number += 1;
		}

		// Send HDR mode notification after the host.service() match to avoid double mutable borrow.
		if send_hdr_mode {
			send_hdr_mode = false;
			if let Some(peer_id) = connected_peer {
				let state = hdr_metadata_rx.borrow_and_update().clone();
				let key = context.keys_rx.borrow().clone();
				tracing::info!("Informing client: HDR session");
				send_hdr_state(
					&mut host,
					peer_id,
					&state,
					extensions.hdr_fallback(),
					&key,
					&mut sequence_number,
					"initial",
				);
			}
		}

		// Check for HDR metadata updates from the video pipeline.
		if context.hdr
			&& hdr_metadata_rx.has_changed().unwrap_or(false)
			&& let Some(peer_id) = connected_peer
		{
			let state = hdr_metadata_rx.borrow_and_update().clone();
			let key = context.keys_rx.borrow().clone();
			send_hdr_state(
				&mut host,
				peer_id,
				&state,
				extensions.hdr_fallback(),
				&key,
				&mut sequence_number,
				"metadata update",
			);
		}
		// And from the guests' pipelines, once their streams started.
		if context.hdr {
			for (peer_id, guest) in guests.iter_mut() {
				let Some(hdr_mode) = guest.hdr_mode.as_mut() else {
					continue;
				};
				if !guest.started || !hdr_mode.has_changed().unwrap_or(false) {
					continue;
				}
				let state = hdr_mode.borrow_and_update().clone();
				let key = guest.link.keys_rx.borrow().clone();
				send_hdr_state(
					&mut host,
					*peer_id,
					&state,
					extensions.hdr_fallback(),
					&key,
					&mut guest.sequence_number,
					"guest metadata update",
				);
			}
		}
	}

	extensions.client_left();
	tracing::debug!("Control stream stopped.");

	// Notify the client of graceful termination before closing the connection.
	// NVST_DISCONN_SERVER_TERMINATED_CLOSED (0x80030023) is recognized by the
	// client as a graceful shutdown so it does not display an error.
	let termination_payload = build_termination_payload(0x80030023);
	if let Some(peer_id) = connected_peer {
		let key = context.keys_rx.borrow().clone();
		send_to_peer(
			&mut host,
			peer_id,
			&key,
			sequence_number,
			&termination_payload,
			"termination",
		);
	}
	for (peer_id, guest) in guests.drain() {
		end_guest(&mut host, peer_id, guest, SessionShutdownReason::ManagerShutdown);
	}
	guest_links.end_all(SessionShutdownReason::ManagerShutdown);
	let _ = host.flush().await;

	// Explicitly drop the ENet host before the delay shutdown token
	// to ensure the socket is released before wait_shutdown_complete
	// returns. Without this, the next session's control stream may
	// fail to bind to the same port.
	drop(host);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_short_input_message_is_refused() {
		for body in 0..4u8 {
			let mut message = vec![0x06, 0x02, body, 0];
			message.extend(std::iter::repeat_n(0, usize::from(body)));
			assert!(ControlMessage::from_bytes(&message).is_err(), "{body}");
		}
	}

	#[test]
	fn only_messages_under_the_clients_key_open() {
		let seal = |keys: &SessionKeyData| {
			let mut payload = vec![0x02, 0x03, 0, 0];
			let tag = Aead::session(keys.ciphers.cipher, keys)
				.unwrap()
				.seal(&control_nonce(7, b'C'), b"", &mut payload)
				.unwrap();
			let length = (4 + ENCRYPTION_TAG_LENGTH + payload.len()) as u16;
			EncryptedControlMessage {
				length,
				sequence_number: 7,
				tag,
				payload,
			}
			.as_bytes()
		};
		let keys = SessionKeyData::new(vec![1; 16], 1);
		let other = SessionKeyData::new(vec![2; 16], 1);
		assert_eq!(open_message(&keys, &seal(&keys)), Some(vec![0x02, 0x03, 0, 0]));
		assert_eq!(open_message(&keys, &seal(&other)), None);
		// A plain request for a key frame.
		assert_eq!(open_message(&keys, &[0x02, 0x03, 0, 0]), None);
	}
}
