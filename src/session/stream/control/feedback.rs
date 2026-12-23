use tokio_enet::PacketMode;

use crate::session::stream::control::ControlMessageType;
use crate::session::stream::control::capture_timing::CLOCK_REPLY_MESSAGE;
use crate::session::stream::control::repeat_input::INPUT_REPEAT_MESSAGE;
use crate::session::stream::video::host_timing::CLOCK_SYNC_MESSAGE;

#[derive(Debug)]
pub(crate) enum FeedbackCommand {
	Rumble(RumbleCommand),
	RumbleTriggers(RumbleTriggersCommand),
	SetLed(SetLedCommand),
	EnableMotionEvent(EnableMotionEventCommand),
	TriggerEffect(TriggerEffectCommand),
	/// An extension message ([`crate::extensions`]): its type and the bytes after the length.
	Extension {
		kind: u16,
		body: Vec<u8>,
	},
}

impl FeedbackCommand {
	/// Whether this is sound for a pad, which is worthless when it comes late.
	pub fn is_sound(&self) -> bool {
		use crate::session::stream::control::input::pad_sound::{HAPTICS_MESSAGE, SPEAKER_MESSAGE};
		matches!(
			self,
			Self::Extension {
				kind: HAPTICS_MESSAGE | SPEAKER_MESSAGE,
				..
			}
		)
	}

	/// How the message goes to the client: what is worthless late does not wait for a lost packet.
	pub fn mode(&self) -> PacketMode {
		let clock_or_input = matches!(
			self,
			Self::Extension {
				kind: CLOCK_REPLY_MESSAGE | CLOCK_SYNC_MESSAGE | INPUT_REPEAT_MESSAGE,
				..
			}
		);
		if clock_or_input || self.is_sound() {
			PacketMode::Unsequenced
		} else {
			PacketMode::ReliableSequenced
		}
	}

	pub fn as_packet(&self) -> Vec<u8> {
		match self {
			FeedbackCommand::Rumble(command) => command.as_packet().to_vec(),
			FeedbackCommand::RumbleTriggers(command) => command.as_packet().to_vec(),
			FeedbackCommand::SetLed(command) => command.as_packet().to_vec(),
			FeedbackCommand::EnableMotionEvent(command) => command.as_packet().to_vec(),
			FeedbackCommand::TriggerEffect(command) => command.as_packet().to_vec(),
			FeedbackCommand::Extension { kind, body } => {
				let mut packet = Vec::with_capacity(4 + body.len());
				packet.extend(kind.to_le_bytes());
				packet.extend((body.len() as u16).to_le_bytes());
				packet.extend(body);
				packet
			},
		}
	}
}

#[derive(Debug)]
pub(crate) struct RumbleCommand {
	pub id: u16,
	pub low_frequency: u16,
	pub high_frequency: u16,
}

impl RumbleCommand {
	const HEADER_LENGTH: usize =
		std::mem::size_of::<u16>() // Feedback type.
		+ std::mem::size_of::<u16>() // Payload length.
	;
	const PAYLOAD_LENGTH: usize =
		std::mem::size_of::<u32>() // Padding.
		+ std::mem::size_of::<u16>() // ID of the gamepad.
		+ std::mem::size_of::<u16>() // Low frequency.
		+ std::mem::size_of::<u16>() // High frequency.
	;

	pub fn as_packet(&self) -> [u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH] {
		let mut buffer = [0u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH];

		buffer[0..2].copy_from_slice(&(ControlMessageType::RumbleData as u16).to_le_bytes());
		buffer[2..4].copy_from_slice(&(Self::PAYLOAD_LENGTH as u16).to_le_bytes());
		// buffer[4..8].copy_from_slice(&[0, 0, 0, 0]); // Padding.
		buffer[8..10].copy_from_slice(&self.id.to_le_bytes());
		buffer[10..12].copy_from_slice(&self.low_frequency.to_le_bytes());
		buffer[12..14].copy_from_slice(&self.high_frequency.to_le_bytes());

		buffer
	}
}

/// The strength of the motors in the triggers (Xbox impulse triggers).
#[derive(Debug)]
pub(crate) struct RumbleTriggersCommand {
	pub id: u16,
	pub left: u16,
	pub right: u16,
}

impl RumbleTriggersCommand {
	const HEADER_LENGTH: usize =
		std::mem::size_of::<u16>() // Feedback type.
		+ std::mem::size_of::<u16>() // Payload length.
	;
	const PAYLOAD_LENGTH: usize =
		std::mem::size_of::<u16>() // ID of the gamepad.
		+ std::mem::size_of::<u16>() // Left trigger.
		+ std::mem::size_of::<u16>() // Right trigger.
	;

	pub fn as_packet(&self) -> [u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH] {
		let mut buffer = [0u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH];

		buffer[0..2].copy_from_slice(&(ControlMessageType::RumbleTriggers as u16).to_le_bytes());
		buffer[2..4].copy_from_slice(&(Self::PAYLOAD_LENGTH as u16).to_le_bytes());
		buffer[4..6].copy_from_slice(&self.id.to_le_bytes());
		buffer[6..8].copy_from_slice(&self.left.to_le_bytes());
		buffer[8..10].copy_from_slice(&self.right.to_le_bytes());

		buffer
	}
}

/// The type of the message that sets a controller's light. From a client, the same number is
/// something else (see [`crate::session::stream::video::loss_pace`]).
const SET_RGB_LED: u16 = 0x5502;

#[derive(Debug)]
pub(crate) struct SetLedCommand {
	pub id: u16,
	pub rgb: (u8, u8, u8),
}

impl SetLedCommand {
	const HEADER_LENGTH: usize =
		std::mem::size_of::<u16>() // Feedback type.
		+ std::mem::size_of::<u16>() // Payload length.
	;
	const PAYLOAD_LENGTH: usize =
		std::mem::size_of::<u16>() // ID of the gamepad.
		+ 3 * std::mem::size_of::<u8>() // RGB values.
	;

	pub fn as_packet(&self) -> [u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH] {
		let mut buffer = [0u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH];

		buffer[0..2].copy_from_slice(&SET_RGB_LED.to_le_bytes());
		buffer[2..4].copy_from_slice(&(Self::PAYLOAD_LENGTH as u16).to_le_bytes());
		buffer[4..6].copy_from_slice(&self.id.to_le_bytes());
		buffer[6] = self.rgb.0;
		buffer[7] = self.rgb.1;
		buffer[8] = self.rgb.2;

		buffer
	}
}

#[derive(Debug)]
pub(crate) struct EnableMotionEventCommand {
	pub id: u16,
	pub report_rate: u16,
	pub motion_type: u8,
}

impl EnableMotionEventCommand {
	const HEADER_LENGTH: usize =
		std::mem::size_of::<u16>() // Feedback type.
		+ std::mem::size_of::<u16>() // Payload length.
	;
	const PAYLOAD_LENGTH: usize =
		std::mem::size_of::<u16>() // ID of the gamepad.
		+ std::mem::size_of::<u16>() // Report rate.
		+ std::mem::size_of::<u8>() // Motion type.
	;

	pub fn as_packet(&self) -> [u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH] {
		let mut buffer = [0u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH];

		buffer[0..2].copy_from_slice(&(ControlMessageType::SetMotionEvent as u16).to_le_bytes());
		buffer[2..4].copy_from_slice(&(Self::PAYLOAD_LENGTH as u16).to_le_bytes());
		buffer[4..6].copy_from_slice(&self.id.to_le_bytes());
		buffer[6..8].copy_from_slice(&self.report_rate.to_le_bytes());
		buffer[8] = self.motion_type;

		buffer
	}
}

#[derive(Debug)]
pub(crate) struct TriggerEffectCommand {
	pub id: u16,
	pub trigger_event_flags: u8,
	pub type_left: u8,
	pub type_right: u8,
	pub left: [u8; 10],
	pub right: [u8; 10],
}

impl TriggerEffectCommand {
	const HEADER_LENGTH: usize = std::mem::size_of::<u16>() // Feedback type.
		+ std::mem::size_of::<u16>(); // Payload length.

	const PAYLOAD_LENGTH: usize = std::mem::size_of::<u16>() // ID of the gamepad.
		+ std::mem::size_of::<u8>() // Trigger event flags.
		+ std::mem::size_of::<u8>() // Type left.
		+ std::mem::size_of::<u8>() // Type right.
		+ 10 * std::mem::size_of::<u8>() // Left trigger effect (10 bytes).
		+ 10 * std::mem::size_of::<u8>(); // Right trigger effect (10 bytes).

	pub fn as_packet(&self) -> [u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH] {
		let mut buffer = [0u8; Self::HEADER_LENGTH + Self::PAYLOAD_LENGTH];

		// Write the header.
		buffer[0..2].copy_from_slice(&(ControlMessageType::SetTriggerEffect as u16).to_le_bytes());
		buffer[2..4].copy_from_slice(&(Self::PAYLOAD_LENGTH as u16).to_le_bytes());

		// Write the payload.
		buffer[4..6].copy_from_slice(&self.id.to_le_bytes());
		buffer[6] = self.trigger_event_flags;
		buffer[7] = self.type_left;
		buffer[8] = self.type_right;
		buffer[9..19].copy_from_slice(&self.left);
		buffer[19..29].copy_from_slice(&self.right);

		buffer
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rumble_triggers_packet() {
		let command = RumbleTriggersCommand {
			id: 2,
			left: 0x1234,
			right: 0xFFFF,
		};
		assert_eq!(
			command.as_packet(),
			[0x00, 0x55, 0x06, 0x00, 0x02, 0x00, 0x34, 0x12, 0xFF, 0xFF]
		);
	}
}
