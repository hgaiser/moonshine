//! A Nintendo Switch Pro Controller over USB.
//!
//! The driver (and SDL) first talk to the pad: USB commands (`0x80 xx`, answered with
//! `0x81 xx`) and subcommands in output report 0x01 (answered with input report 0x21, which
//! acknowledges the subcommand and carries the state). The pad then sends report 0x30 with
//! three motion samples every 15 ms.

use std::time::Duration;

use super::{BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, buttons, scale_i16, uhid};

const REPORT_SIZE: usize = 64;
const FULL_REPORT: u8 = 0x30;
const SUBCOMMAND_REPLY: u8 = 0x21;
const USB_REPLY: u8 = 0x81;

const USB_COMMAND: u8 = 0x80;
const RUMBLE_AND_SUBCOMMAND: u8 = 0x01;
const RUMBLE_ONLY: u8 = 0x10;

const USB_STATUS: u8 = 0x01;
/// "Do not time out": the only USB command that has no reply.
const USB_NO_TIMEOUT: u8 = 0x04;

const SUBCOMMAND_DEVICE_INFO: u8 = 0x02;
const SUBCOMMAND_SPI_READ: u8 = 0x10;

/// Pro Controller, in the device type fields.
const DEVICE_TYPE_PRO: u8 = 0x03;

/// Accelerometer units per g and gyroscope units per degree per second, for the IMU calibration
/// below (accelerometer sensitivity 0x4000 at ±8 g; gyroscope sensitivity 0x343B at 936 dps).
const ACCEL_SCALE: f32 = 4096.0 / GRAVITY;
const GYRO_SCALE: f32 = 13371.0 / 936.0;

/// SPI flash: factory stick calibration at 0x603D (left: above center, center, below center;
/// right: center, below center, above center; each 12-bit X and Y in 3 bytes).
const STICK_CALIBRATION_ADDRESS: u32 = 0x603D;
const STICK_CALIBRATION: [u8; 18] = [
	0xFF, 0xF7, 0x7F, 0x00, 0x08, 0x80, 0xFF, 0xF7, 0x7F, // left
	0x00, 0x08, 0x80, 0xFF, 0xF7, 0x7F, 0xFF, 0xF7, 0x7F, // right
];

/// SPI flash: factory IMU calibration at 0x6020 (accelerometer offsets and sensitivities,
/// gyroscope offsets and sensitivities, little-endian `i16`).
const IMU_CALIBRATION_ADDRESS: u32 = 0x6020;
const IMU_CALIBRATION: [u8; 24] = [
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // accel offset x, y, z
	0x00, 0x40, 0x00, 0x40, 0x00, 0x40, // accel sensitivity (0x4000)
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // gyro offset x, y, z
	0x3B, 0x34, 0x3B, 0x34, 0x3B, 0x34, // gyro sensitivity (0x343B)
];

/// The report descriptor of a Switch Pro Controller.
const DESCRIPTOR: &[u8] = &[
	0x05, 0x01, 0x15, 0x00, 0x09, 0x04, 0xA1, 0x01, 0x85, 0x30, 0x05, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x0A, 0x15,
	0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0A, 0x55, 0x00, 0x65, 0x00, 0x81, 0x02, 0x05, 0x09, 0x19, 0x0B, 0x29, 0x0E,
	0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x81, 0x02, 0x75, 0x01, 0x95, 0x02, 0x81, 0x03, 0x0B, 0x01, 0x00,
	0x01, 0x00, 0xA1, 0x00, 0x0B, 0x30, 0x00, 0x01, 0x00, 0x0B, 0x31, 0x00, 0x01, 0x00, 0x0B, 0x32, 0x00, 0x01, 0x00,
	0x0B, 0x35, 0x00, 0x01, 0x00, 0x15, 0x00, 0x27, 0xFF, 0xFF, 0x00, 0x00, 0x75, 0x10, 0x95, 0x04, 0x81, 0x02, 0xC0,
	0x0B, 0x39, 0x00, 0x01, 0x00, 0x15, 0x00, 0x25, 0x07, 0x35, 0x00, 0x46, 0x3B, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95,
	0x01, 0x81, 0x02, 0x05, 0x09, 0x19, 0x0F, 0x29, 0x12, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x81, 0x02,
	0x75, 0x08, 0x95, 0x34, 0x81, 0x03, 0x06, 0x00, 0xFF, 0x85, 0x21, 0x09, 0x01, 0x75, 0x08, 0x95, 0x3F, 0x81, 0x03,
	0x85, 0x81, 0x09, 0x02, 0x75, 0x08, 0x95, 0x3F, 0x81, 0x03, 0x85, 0x01, 0x09, 0x03, 0x75, 0x08, 0x95, 0x3F, 0x91,
	0x83, 0x85, 0x10, 0x09, 0x04, 0x75, 0x08, 0x95, 0x3F, 0x91, 0x83, 0x85, 0x80, 0x09, 0x05, 0x75, 0x08, 0x95, 0x3F,
	0x91, 0x83, 0x85, 0x82, 0x09, 0x06, 0x75, 0x08, 0x95, 0x3F, 0x91, 0x83, 0xC0,
];

/// Motor strengths for the 101 amplitude steps of the HD rumble encoding.
const RUMBLE_AMPLITUDES: [u16; 101] = [
	0, 514, 775, 921, 1096, 1303, 1550, 1843, 2192, 2606, 3100, 3686, 4383, 5213, 6199, 7372, 7698, 8039, 8395, 8767,
	9155, 9560, 9984, 10426, 10887, 11369, 11873, 12398, 12947, 13520, 14119, 14744, 15067, 15397, 15734, 16079, 16431,
	16790, 17158, 17534, 17918, 18310, 18711, 19121, 19540, 19967, 20405, 20851, 21308, 21775, 22251, 22739, 23236,
	23745, 24265, 24797, 25340, 25894, 26462, 27041, 27633, 28238, 28856, 29488, 30134, 30794, 31468, 32157, 32861,
	33581, 34316, 35068, 35836, 36620, 37422, 38242, 39079, 39935, 40809, 41703, 42616, 43549, 44503, 45477, 46473,
	47491, 48531, 49593, 50679, 51789, 52923, 54082, 55266, 56476, 57713, 58977, 60268, 61588, 62936, 64315, 65535,
];

pub(super) struct SwitchPro {
	mac: [u8; 6],
	timer: u8,
	/// The last rumble sent to the client: every output report repeats it.
	last_rumble: Option<(u16, u16)>,
}

impl SwitchPro {
	pub fn new(mac: [u8; 6]) -> Self {
		Self {
			mac,
			timer: 0,
			last_rumble: None,
		}
	}

	/// The common start of reports 0x30 and 0x21: timer, battery and connection, buttons and
	/// sticks.
	fn write_state(&mut self, report: &mut [u8], state: &PadState) {
		report[1] = self.timer;
		self.timer = self.timer.wrapping_add(1);
		report[2] = battery_and_connection(state);
		// Moonlight's buttons are positional (A is the bottom face button); the Switch's labels
		// are not (its bottom button is B).
		let bits: [(u32, usize, u8); 16] = [
			(buttons::X, 3, 0x01),              // Y
			(buttons::Y, 3, 0x02),              // X
			(buttons::A, 3, 0x04),              // B
			(buttons::B, 3, 0x08),              // A
			(buttons::RIGHT_SHOULDER, 3, 0x40), // R
			(buttons::BACK, 4, 0x01),           // Minus
			(buttons::START, 4, 0x02),          // Plus
			(buttons::RIGHT_STICK, 4, 0x04),
			(buttons::LEFT_STICK, 4, 0x08),
			(buttons::HOME, 4, 0x10),
			(buttons::MISC, 4, 0x20), // Capture
			(buttons::DOWN, 5, 0x01),
			(buttons::UP, 5, 0x02),
			(buttons::RIGHT, 5, 0x04),
			(buttons::LEFT, 5, 0x08),
			(buttons::LEFT_SHOULDER, 5, 0x40), // L
		];
		for (flag, byte, bit) in bits {
			if state.pressed(flag) {
				report[byte] |= bit;
			}
		}
		if state.right_trigger > 0 {
			report[3] |= 0x80; // ZR
		}
		if state.left_trigger > 0 {
			report[5] |= 0x80; // ZL
		}
		write_stick(&mut report[6..9], state.left_stick);
		write_stick(&mut report[9..12], state.right_stick);
	}

	/// The reply to a USB command or a subcommand, if it has one.
	fn reply(&mut self, report: &[u8], state: &PadState) -> Option<Vec<u8>> {
		match *report.first()? {
			USB_COMMAND => {
				let command = *report.get(1)?;
				if command == USB_NO_TIMEOUT {
					return None;
				}
				let mut reply = vec![0u8; REPORT_SIZE];
				reply[0] = USB_REPLY;
				reply[1] = command;
				if command == USB_STATUS {
					reply[3] = DEVICE_TYPE_PRO;
					for (i, byte) in self.mac.iter().rev().enumerate() {
						reply[4 + i] = *byte;
					}
				}
				Some(reply)
			},
			RUMBLE_AND_SUBCOMMAND if report.len() >= 11 => {
				let subcommand = report[10];
				if subcommand == SUBCOMMAND_SPI_READ && report.len() < 16 {
					return None;
				}
				let mut reply = vec![0u8; REPORT_SIZE];
				reply[0] = SUBCOMMAND_REPLY;
				self.write_state(&mut reply, state);
				reply[13] = match subcommand {
					SUBCOMMAND_SPI_READ => 0x90,
					SUBCOMMAND_DEVICE_INFO => 0x82,
					_ => 0x80,
				};
				reply[14] = subcommand;
				match subcommand {
					SUBCOMMAND_SPI_READ => spi_read(&mut reply, &report[11..16]),
					SUBCOMMAND_DEVICE_INFO => {
						// Firmware 4.33, Pro Controller, the address, "use the SPI colors".
						reply[15..19].copy_from_slice(&[0x04, 0x33, DEVICE_TYPE_PRO, 0x02]);
						reply[19..25].copy_from_slice(&self.mac);
						reply[25] = 0x01;
						reply[26] = 0x01;
					},
					_ => {},
				}
				Some(reply)
			},
			_ => None,
		}
	}
}

/// Battery level (0, 2, 4, 6, 8 for full) in the high nibble with 0x10 for charging, and 0x01:
/// powered over USB.
fn battery_and_connection(state: &PadState) -> u8 {
	let level = ((u32::from(state.battery_percent.min(100)) * 4 + 50) / 100) as u8 * 2;
	let charging = if state.battery_state == BatteryState::Charging {
		0x10
	} else {
		0
	};
	(level << 4) | charging | 0x01
}

/// A stick as two 12-bit values (X, then Y up), in 3 bytes.
fn write_stick(bytes: &mut [u8], (x, y): (i16, i16)) {
	let (x, y) = (axis_u12(x), axis_u12(y));
	bytes[0] = (x & 0xFF) as u8;
	bytes[1] = ((x >> 8) & 0x0F) as u8 | ((y & 0x0F) << 4) as u8;
	bytes[2] = (y >> 4) as u8;
}

/// A stick axis as `0..=4095`, 2048 in the middle.
fn axis_u12(value: i16) -> u16 {
	let value = (i32::from(value) + 32768) as u32;
	((value * 4095 + 32767) / 65535) as u16
}

/// Answer an SPI flash read: echo the address and size, then the data at that address.
fn spi_read(reply: &mut [u8], request: &[u8]) {
	let address = u32::from_le_bytes([request[0], request[1], request[2], request[3]]);
	let size = usize::from(request[4]);
	reply[15..20].copy_from_slice(request);
	for (region_address, data) in [
		(STICK_CALIBRATION_ADDRESS, &STICK_CALIBRATION[..]),
		(IMU_CALIBRATION_ADDRESS, &IMU_CALIBRATION[..]),
	] {
		for i in 0..size.min(REPORT_SIZE - 20) {
			let at = address as usize + i;
			if let Some(byte) = at.checked_sub(region_address as usize).and_then(|o| data.get(o)) {
				reply[20 + i] = *byte;
			}
		}
	}
}

/// One rumble frame (4 bytes) as motor strengths (low band, high band), or `None` if it is not
/// a valid frame.
fn decode_rumble_frame(frame: &[u8]) -> Option<(u16, u16)> {
	let high = RUMBLE_AMPLITUDES.get(usize::from(frame[1] & 0xFE) / 2)?;
	if !(0x40..=0x72).contains(&frame[3]) {
		return None;
	}
	let low_index = usize::from(frame[3] - 0x40) * 2 + usize::from(frame[2] & 0x80 != 0);
	let low = RUMBLE_AMPLITUDES.get(low_index)?;
	Some((*low, *high))
}

/// The rumble of an output report 0x01 or 0x10: the stronger of the two motors in each band.
fn decode_rumble(report: &[u8]) -> Option<(u16, u16)> {
	if report.len() < 10 || !matches!(report[0], RUMBLE_AND_SUBCOMMAND | RUMBLE_ONLY) {
		return None;
	}
	let left = decode_rumble_frame(&report[2..6])?;
	let right = decode_rumble_frame(&report[6..10])?;
	Some((left.0.max(right.0), left.1.max(right.1)))
}

/// One motion sample: accelerometer, then gyroscope, each X, Y, Z. The pad's axes are SDL's
/// (-Z, -X, Y).
fn write_imu_sample(bytes: &mut [u8], state: &PadState) {
	let axes = |v: [f32; 3]| [-v[2], -v[0], v[1]];
	let values = axes(state.accel)
		.map(|v| scale_i16(v, ACCEL_SCALE))
		.into_iter()
		.chain(axes(state.gyro).map(|v| scale_i16(v, GYRO_SCALE)));
	for (i, value) in values.enumerate() {
		bytes[2 * i..2 * i + 2].copy_from_slice(&value.to_le_bytes());
	}
}

impl Profile for SwitchPro {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_USB,
			vendor: 0x057E,
			product: 0x2009,
			version: 0x0210,
			descriptor: DESCRIPTOR,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		let mut report = vec![0u8; REPORT_SIZE];
		report[0] = FULL_REPORT;
		self.write_state(&mut report, state);
		for offset in [13, 25, 37] {
			write_imu_sample(&mut report[offset..offset + 12], state);
		}
		report
	}

	fn output_report(&mut self, report: &[u8], state: &PadState, reaction: &mut Reaction) {
		if let Some((low, high)) = decode_rumble(report)
			&& self.last_rumble != Some((low, high))
		{
			self.last_rumble = Some((low, high));
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: low,
				high_frequency: high,
			});
		}
		if let Some(reply) = self.reply(report, state) {
			reaction.replies.push(reply);
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(Duration::from_millis(15))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x03, 0x00];

	fn output(pad: &mut SwitchPro, report: &[u8]) -> Reaction {
		let mut reaction = Reaction::default();
		pad.output_report(report, &PadState::default(), &mut reaction);
		reaction
	}

	#[test]
	fn neutral_report() {
		let mut pad = SwitchPro::new(MAC);
		let report = pad.input_report(&PadState::default());
		assert_eq!(report.len(), 64);
		assert_eq!(
			&report[0..13],
			&[
				0x30, 0x00, 0x81, 0x00, 0x00, 0x00, 0x00, 0x08, 0x80, 0x00, 0x08, 0x80, 0x00
			]
		);
		// Gravity on SDL's Y is the pad's Z: 4096.
		assert_eq!(&report[13..25], &[0, 0, 0, 0, 0x00, 0x10, 0, 0, 0, 0, 0, 0]);
		assert_eq!(&report[13..25], &report[25..37]);
		assert_eq!(&report[13..25], &report[37..49]);
		assert_eq!(pad.input_report(&PadState::default())[1], 1);
	}

	#[test]
	fn buttons_sticks_and_motion() {
		let mut pad = SwitchPro::new(MAC);
		let state = PadState {
			buttons: buttons::A | buttons::X | buttons::START | buttons::MISC | buttons::LEFT | buttons::LEFT_SHOULDER,
			left_trigger: 1,
			right_trigger: 0,
			left_stick: (32767, -32768),
			right_stick: (-32768, 32767),
			accel: [GRAVITY, 0.0, 0.0],
			gyro: [0.0, 0.0, 90.0],
			battery_state: BatteryState::Charging,
			battery_percent: 50,
			..Default::default()
		};
		let report = pad.input_report(&state);
		// B and Y, Plus and Capture, Left, L and ZL.
		assert_eq!(&report[2..6], &[0x51, 0x05, 0x22, 0xC8]);
		// Left: X 4095, Y 0. Right: X 0, Y 4095.
		assert_eq!(&report[6..12], &[0xFF, 0x0F, 0x00, 0x00, 0xF0, 0xFF]);
		// accel x (SDL) = -Y (pad): -4096; gyro z (SDL) = -X (pad): -90 * 13371 / 936 = -1286.
		assert_eq!(&report[13..25], &[0, 0, 0x00, 0xF0, 0, 0, 0xFA, 0xFA, 0, 0, 0, 0]);
	}

	#[test]
	fn usb_handshake() {
		let mut pad = SwitchPro::new(MAC);
		let reaction = output(&mut pad, &[0x80, 0x01]);
		assert_eq!(
			&reaction.replies[0][0..10],
			&[0x81, 0x01, 0x00, 0x03, 0x00, 0x03, 0x33, 0x22, 0x11, 0x00]
		);
		let reaction = output(&mut pad, &[0x80, 0x02]);
		assert_eq!(&reaction.replies[0][0..3], &[0x81, 0x02, 0x00]);
		assert!(output(&mut pad, &[0x80, 0x04]).replies.is_empty());
	}

	/// Output report 0x01 with neutral rumble and a subcommand.
	fn subcommand(id: u8, data: &[u8]) -> Vec<u8> {
		let mut report = vec![0x01, 0x05, 0x00, 0x01, 0x40, 0x40, 0x00, 0x01, 0x40, 0x40, id];
		report.extend_from_slice(data);
		report.resize(49, 0);
		report
	}

	#[test]
	fn subcommand_replies() {
		let mut pad = SwitchPro::new(MAC);
		let reaction = output(&mut pad, &subcommand(0x02, &[]));
		let reply = &reaction.replies[0];
		assert_eq!(reply[0], 0x21);
		assert_eq!(
			&reply[13..27],
			&[
				0x82, 0x02, 0x04, 0x33, 0x03, 0x02, 0x00, 0x11, 0x22, 0x33, 0x03, 0x00, 0x01, 0x01
			]
		);
		// Neutral rumble is reported once.
		assert_eq!(
			reaction.feedback,
			vec![Feedback::Rumble {
				low_frequency: 0,
				high_frequency: 0
			}]
		);

		let reaction = output(&mut pad, &subcommand(0x48, &[0x01]));
		assert_eq!(&reaction.replies[0][13..15], &[0x80, 0x48]);
		assert!(reaction.feedback.is_empty());

		// Read the left stick's calibration and the IMU calibration.
		let reaction = output(&mut pad, &subcommand(0x10, &[0x3D, 0x60, 0x00, 0x00, 0x12]));
		let reply = &reaction.replies[0];
		assert_eq!(&reply[13..20], &[0x90, 0x10, 0x3D, 0x60, 0x00, 0x00, 0x12]);
		assert_eq!(&reply[20..38], &STICK_CALIBRATION);
		let reaction = output(&mut pad, &subcommand(0x10, &[0x20, 0x60, 0x00, 0x00, 0x18]));
		assert_eq!(&reaction.replies[0][20..44], &IMU_CALIBRATION);
		// User calibration: no magic, so the factory calibration applies.
		let reaction = output(&mut pad, &subcommand(0x10, &[0x10, 0x80, 0x00, 0x00, 0x16]));
		assert!(reaction.replies[0][20..42].iter().all(|b| *b == 0));
	}

	#[test]
	fn decodes_rumble() {
		let mut pad = SwitchPro::new(MAC);
		// High band amplitude code 0xC8 (step 100), low band 0x72 (step 100) on the left motor;
		// step 1 for both on the right motor.
		let report = [0x10, 0x00, 0x74, 0xC8, 0x3D, 0x72, 0x74, 0x02, 0xBD, 0x40];
		assert_eq!(
			output(&mut pad, &report).feedback,
			vec![Feedback::Rumble {
				low_frequency: 65535,
				high_frequency: 65535
			}]
		);
		assert_eq!(
			decode_rumble(&[0x10, 0, 0x74, 0x02, 0xBD, 0x40, 0, 0x01, 0x40, 0x40]),
			Some((514, 514))
		);
		assert_eq!(
			decode_rumble(&[0x10, 0, 0x00, 0x01, 0x40, 0x10, 0, 0x01, 0x40, 0x40]),
			None
		);
	}
}
