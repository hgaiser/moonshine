use tokio::sync::mpsc;

use crate::session::stream::control::ControlMessageType;

/// Queue a burst for the next ENet service call instead of waiting up to 10 ms per command.
/// Limit each turn to one channel capacity so producers can't starve input or shutdown.
pub(super) fn pending_batch(rx: &mut mpsc::Receiver<FeedbackCommand>) -> impl Iterator<Item = FeedbackCommand> {
	let limit = rx.max_capacity();
	std::iter::from_fn(|| rx.try_recv().ok()).take(limit)
}

#[derive(Debug)]
pub(crate) enum FeedbackCommand {
	Rumble(RumbleCommand),
	RumbleTriggers(RumbleTriggersCommand),
	SetLed(SetLedCommand),
	EnableMotionEvent(EnableMotionEventCommand),
	TriggerEffect(TriggerEffectCommand),
}

impl FeedbackCommand {
	pub fn as_packet(&self) -> Vec<u8> {
		match self {
			FeedbackCommand::Rumble(command) => command.as_packet().to_vec(),
			FeedbackCommand::RumbleTriggers(command) => command.as_packet().to_vec(),
			FeedbackCommand::SetLed(command) => command.as_packet().to_vec(),
			FeedbackCommand::EnableMotionEvent(command) => command.as_packet().to_vec(),
			FeedbackCommand::TriggerEffect(command) => command.as_packet().to_vec(),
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

		buffer[0..2].copy_from_slice(&(ControlMessageType::SetRgbLed as u16).to_le_bytes());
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
	fn feedback_batch_yields_even_when_producers_refill_the_channel() {
		let (tx, mut rx) = mpsc::channel(2);
		let rumble = |strength| {
			FeedbackCommand::Rumble(RumbleCommand {
				id: 0,
				low_frequency: strength,
				high_frequency: strength,
			})
		};
		tx.blocking_send(rumble(100)).unwrap();
		tx.blocking_send(rumble(0)).unwrap();

		{
			let mut batch = pending_batch(&mut rx);
			assert_eq!(batch.next().unwrap().as_packet(), rumble(100).as_packet());
			tx.blocking_send(FeedbackCommand::EnableMotionEvent(EnableMotionEventCommand {
				id: 0,
				report_rate: 100,
				motion_type: 1,
			}))
			.unwrap();
			assert_eq!(batch.next().unwrap().as_packet(), rumble(0).as_packet());
			assert!(batch.next().is_none());
		}

		let mut next = pending_batch(&mut rx);
		assert!(matches!(next.next(), Some(FeedbackCommand::EnableMotionEvent(_))));
		assert!(next.next().is_none());
	}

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
