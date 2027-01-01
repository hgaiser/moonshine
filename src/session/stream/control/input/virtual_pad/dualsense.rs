//! A wired DualSense (PS5) pad. [`super::usb`] has its descriptors.

use std::time::{Duration, Instant};

use super::{
	BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, TouchPoint, axis_u8, axis_u8_inverted,
	buttons, scale_i16, uhid, usb,
};

const INPUT_REPORT: u8 = 0x01;
const INPUT_REPORT_SIZE: usize = 64;
const OUTPUT_REPORT: u8 = 0x02;
const OUTPUT_REPORT_SIZE: usize = 48;

const CALIBRATION_REPORT: u8 = 0x05;
const PAIRING_REPORT: u8 = 0x09;
const FIRMWARE_REPORT: u8 = 0x20;

// Output report flags.
const FLAG0_RUMBLE: u8 = 0x01;
const FLAG0_RIGHT_TRIGGER: u8 = 0x04;
const FLAG0_LEFT_TRIGGER: u8 = 0x08;
/// The volumes and the sound's route in the first flags; the microphone's light and mute in the
/// second.
const FLAG0_SOUND: u8 = 0xF0;
const FLAG1_MICROPHONE: u8 = 0x03;
const FLAG1_LIGHTBAR: u8 = 0x04;
const FLAG2_COMPATIBLE_VIBRATION: u8 = 0x04;

/// Gyroscope units per degree per second, and accelerometer units per g, for the calibration
/// below (plus and minus 10000 for each axis, gyro speed 500 + 500).
const GYRO_SCALE: f32 = 20.0;
const ACCEL_SCALE: f32 = 10000.0 / GRAVITY;

/// The touchpad's resolution.
const TOUCHPAD_WIDTH: f32 = 1920.0;
const TOUCHPAD_HEIGHT: f32 = 1080.0;

/// Feature report 0x05: the motion sensors' calibration.
const CALIBRATION: [u8; 41] = [
	0x05, // Report ID
	0x00, 0x00, // gyro pitch bias
	0x00, 0x00, // gyro yaw bias
	0x00, 0x00, // gyro roll bias
	0x10, 0x27, // gyro pitch plus (10000)
	0xF0, 0xD8, // gyro pitch minus (-10000)
	0x10, 0x27, // gyro yaw plus
	0xF0, 0xD8, // gyro yaw minus
	0x10, 0x27, // gyro roll plus
	0xF0, 0xD8, // gyro roll minus
	0xF4, 0x01, // gyro speed plus (500)
	0xF4, 0x01, // gyro speed minus (500)
	0x10, 0x27, // accel x plus
	0xF0, 0xD8, // accel x minus
	0x10, 0x27, // accel y plus
	0xF0, 0xD8, // accel y minus
	0x10, 0x27, // accel z plus
	0xF0, 0xD8, // accel z minus
	0x0B, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Feature report 0x09: pairing information. Bytes 1 to 6 hold the pad's address, reversed.
const PAIRING: [u8; 20] = [
	0x09, 0x74, 0xE7, 0xD6, 0x3A, 0x53, 0x35, 0x08, 0x25, 0x00, 0x1E, 0x00, 0xEE, 0x74, 0xD0, 0xBC, 0x00, 0x00, 0x00,
	0x00,
];

/// Feature report 0x20: firmware information (build date, hardware and firmware versions).
const FIRMWARE: [u8; 64] = [
	0x20, 0x4A, 0x75, 0x6E, 0x20, 0x31, 0x39, 0x20, 0x32, 0x30, 0x32, 0x33, 0x31, 0x34, 0x3A, 0x34, 0x37, 0x3A, 0x33,
	0x34, 0x03, 0x00, 0x44, 0x00, 0x08, 0x02, 0x00, 0x01, 0x36, 0x00, 0x00, 0x01, 0xC1, 0xC8, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x54, 0x01, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x0B, 0x00, 0x01, 0x00, 0x06,
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub(super) struct DualSense {
	mac: [u8; 6],
	sequence: u8,
	start: Instant,
	/// The last trigger effects sent to the client, as (type, parameters), left and right.
	/// Programs repeat them in every output report.
	last_left_effect: Option<(u8, [u8; 10])>,
	last_right_effect: Option<(u8, [u8; 10])>,
	/// The last sound settings sent to the client.
	last_sound: Option<[u8; 8]>,
}

impl DualSense {
	pub fn new(mac: [u8; 6]) -> Self {
		Self {
			mac,
			sequence: 0,
			start: Instant::now(),
			last_left_effect: None,
			last_right_effect: None,
			last_sound: None,
		}
	}
}

/// The PlayStation pads' battery byte: charge in tens of percent (low nibble) and state.
pub(super) fn battery_byte(state: &PadState) -> u8 {
	let charge = (state.battery_percent / 10).min(10);
	let status = match state.battery_state {
		BatteryState::Discharging => 0x0,
		BatteryState::Charging => 0x1,
		BatteryState::Full => 0x2,
	};
	charge | (status << 4)
}

/// A touch point as the PlayStation pads report it: 7-bit id and an inactive bit, then 12-bit X
/// and Y.
pub(super) fn touch_point(point: &TouchPoint, height: f32) -> [u8; 4] {
	let x = (point.x.clamp(0.0, 1.0) * (TOUCHPAD_WIDTH - 1.0)).round() as u16;
	let y = (point.y.clamp(0.0, 1.0) * (height - 1.0)).round() as u16;
	[
		(point.id & 0x7F) | if point.active { 0 } else { 0x80 },
		(x & 0xFF) as u8,
		((x >> 8) & 0x0F) as u8 | ((y & 0x0F) << 4) as u8,
		(y >> 4) as u8,
	]
}

/// The face buttons and the hat, as the first button byte of the PlayStation pads.
pub(super) fn buttons0(state: &PadState) -> u8 {
	let mut byte = state.hat();
	for (flag, bit) in [
		(buttons::X, 0x10),
		(buttons::A, 0x20),
		(buttons::B, 0x40),
		(buttons::Y, 0x80),
	] {
		if state.pressed(flag) {
			byte |= bit;
		}
	}
	byte
}

/// Shoulders, triggers, Create/Share, Options and the sticks, as the second button byte.
pub(super) fn buttons1(state: &PadState) -> u8 {
	let mut byte = 0;
	for (flag, bit) in [
		(buttons::LEFT_SHOULDER, 0x01),
		(buttons::RIGHT_SHOULDER, 0x02),
		(buttons::BACK, 0x10),
		(buttons::START, 0x20),
		(buttons::LEFT_STICK, 0x40),
		(buttons::RIGHT_STICK, 0x80),
	] {
		if state.pressed(flag) {
			byte |= bit;
		}
	}
	if state.left_trigger > 0 {
		byte |= 0x04;
	}
	if state.right_trigger > 0 {
		byte |= 0x08;
	}
	byte
}

/// Write gyro and accelerometer, 6 little-endian `i16`, at `offset`, with the given units per
/// degree per second and per m/s².
pub(super) fn write_motion(report: &mut [u8], offset: usize, state: &PadState, gyro_scale: f32, accel_scale: f32) {
	for i in 0..3 {
		let gyro = scale_i16(state.gyro[i], gyro_scale).to_le_bytes();
		let accel = scale_i16(state.accel[i], accel_scale).to_le_bytes();
		report[offset + 2 * i..offset + 2 * i + 2].copy_from_slice(&gyro);
		report[offset + 6 + 2 * i..offset + 6 + 2 * i + 2].copy_from_slice(&accel);
	}
}

impl Profile for DualSense {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_USB,
			vendor: 0x054C,
			product: 0x0CE6,
			version: 0x0100,
			descriptor: &usb::DUALSENSE_HID_REPORT,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		self.sequence = if self.sequence >= 254 { 0 } else { self.sequence + 1 };
		// The sensor timestamp counts in units of 1/3 µs.
		let timestamp = (self.start.elapsed().as_nanos() / 333) as u32;

		let mut report = vec![0u8; INPUT_REPORT_SIZE];
		report[0] = INPUT_REPORT;
		report[1] = axis_u8(state.left_stick.0);
		report[2] = axis_u8_inverted(state.left_stick.1);
		report[3] = axis_u8(state.right_stick.0);
		report[4] = axis_u8_inverted(state.right_stick.1);
		report[5] = state.left_trigger;
		report[6] = state.right_trigger;
		report[7] = self.sequence;
		report[8] = buttons0(state);
		report[9] = buttons1(state);
		for (flag, bit) in [(buttons::HOME, 0x01), (buttons::TOUCHPAD, 0x02), (buttons::MISC, 0x04)] {
			if state.pressed(flag) {
				report[10] |= bit;
			}
		}
		write_motion(&mut report, 16, state, GYRO_SCALE, ACCEL_SCALE);
		report[28..32].copy_from_slice(&timestamp.to_le_bytes());
		report[33..37].copy_from_slice(&touch_point(&state.touch[0], TOUCHPAD_HEIGHT));
		report[37..41].copy_from_slice(&touch_point(&state.touch[1], TOUCHPAD_HEIGHT));
		report[53] = battery_byte(state);
		report[54] = 0x0C;
		report
	}

	/// An empty report for an unknown number, as vds does.
	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		Some(match number {
			CALIBRATION_REPORT => CALIBRATION.to_vec(),
			PAIRING_REPORT => {
				let mut report = PAIRING.to_vec();
				for (i, byte) in self.mac.iter().rev().enumerate() {
					report[1 + i] = *byte;
				}
				report
			},
			FIRMWARE_REPORT => FIRMWARE.to_vec(),
			_ => {
				let mut report = vec![0; 64];
				report[0] = number;
				report
			},
		})
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		if report.len() < OUTPUT_REPORT_SIZE || report[0] != OUTPUT_REPORT {
			tracing::trace!("Unhandled DualSense output report: {report:02x?}");
			return;
		}
		let common = &report[1..];
		let (flag0, flag1, flag2) = (common[0], common[1], common[38]);

		if flag0 & FLAG0_RUMBLE != 0 || flag2 & FLAG2_COMPATIBLE_VIBRATION != 0 {
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: u16::from(common[3]) * 257,
				high_frequency: u16::from(common[2]) * 257,
			});
		} else if flag0 == 0 && flag1 == 0 && flag2 == 0 {
			// A report with no flags stops the motors.
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: 0,
				high_frequency: 0,
			});
		}

		let right = (common[10], common[11..21].try_into().unwrap_or_default());
		let left = (common[21], common[22..32].try_into().unwrap_or_default());
		let right_changed = flag0 & FLAG0_RIGHT_TRIGGER != 0 && self.last_right_effect != Some(right);
		let left_changed = flag0 & FLAG0_LEFT_TRIGGER != 0 && self.last_left_effect != Some(left);
		if right_changed || left_changed {
			if flag0 & FLAG0_RIGHT_TRIGGER != 0 {
				self.last_right_effect = Some(right);
			}
			if flag0 & FLAG0_LEFT_TRIGGER != 0 {
				self.last_left_effect = Some(left);
			}
			reaction.feedback.push(Feedback::TriggerEffect {
				flags: flag0 & (FLAG0_LEFT_TRIGGER | FLAG0_RIGHT_TRIGGER),
				type_left: left.0,
				type_right: right.0,
				left: left.1,
				right: right.1,
			});
		}

		if flag1 & FLAG1_LIGHTBAR != 0 {
			reaction.feedback.push(Feedback::Led {
				red: common[44],
				green: common[45],
				blue: common[46],
			});
		}

		let sound = [
			flag0 & FLAG0_SOUND,
			flag1 & FLAG1_MICROPHONE,
			common[4],
			common[5],
			common[6],
			common[7],
			common[8],
			common[9],
		];
		if sound[..2] != [0, 0] && self.last_sound != Some(sound) {
			self.last_sound = Some(sound);
			reaction.feedback.push(Feedback::SoundControl(sound));
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(Duration::from_millis(4))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x02, 0x00];

	#[test]
	fn buttons_sticks_triggers_and_motion() {
		let mut pad = DualSense::new(MAC);
		let state = PadState {
			buttons: buttons::A
				| buttons::Y
				| buttons::UP
				| buttons::RIGHT
				| buttons::LEFT_SHOULDER
				| buttons::START
				| buttons::HOME
				| buttons::TOUCHPAD
				| buttons::MISC,
			left_trigger: 0x40,
			right_trigger: 0,
			left_stick: (32767, 32767),
			right_stick: (-32768, -32768),
			accel: [0.0, GRAVITY, -GRAVITY],
			gyro: [90.0, -45.0, 0.5],
			touch: [
				TouchPoint {
					id: 5,
					active: true,
					x: 1.0,
					y: 1.0,
				},
				TouchPoint::default(),
			],
			battery_state: BatteryState::Charging,
			battery_percent: 57,
		};
		let report = pad.input_report(&state);
		assert_eq!(
			&report[1..12],
			&[0xFF, 0x00, 0x00, 0xFF, 0x40, 0x00, 0x01, 0xA1, 0x25, 0x07, 0x00]
		);
		// Gyro 90 * 20 = 1800, -45 * 20 = -900, 0.5 * 20 = 10; accel 1 g = 10000.
		assert_eq!(
			&report[16..28],
			&[0x08, 0x07, 0x7C, 0xFC, 0x0A, 0x00, 0x00, 0x00, 0x10, 0x27, 0xF0, 0xD8]
		);
		// x = 1919 = 0x77F, y = 1079 = 0x437.
		assert_eq!(&report[33..37], &[0x05, 0x7F, 0x77, 0x43]);
		assert_eq!(report[53], 0x15);
	}

	#[test]
	fn feature_reports() {
		let mut pad = DualSense::new(MAC);
		let pairing = pad.feature_report(PAIRING_REPORT).unwrap();
		assert_eq!(&pairing[0..8], &[0x09, 0x00, 0x02, 0x33, 0x22, 0x11, 0x00, 0x08]);
		assert_eq!(pad.feature_report(CALIBRATION_REPORT).unwrap(), CALIBRATION);
		assert_eq!(pad.feature_report(FIRMWARE_REPORT).unwrap().len(), 64);
		let unknown = pad.feature_report(0x22).unwrap();
		assert_eq!((unknown.len(), unknown[0], unknown[1]), (64, 0x22, 0));
	}

	#[test]
	fn parses_rumble_and_lightbar() {
		let mut pad = DualSense::new(MAC);
		let mut report = [0u8; OUTPUT_REPORT_SIZE];
		report[0] = OUTPUT_REPORT;
		report[1] = FLAG0_RUMBLE | 0x02;
		report[2] = FLAG1_LIGHTBAR;
		report[3] = 0xFF; // right (high frequency)
		report[4] = 0x80; // left (low frequency)
		report[45..48].copy_from_slice(&[0x10, 0x20, 0x30]);
		let mut reaction = Reaction::default();
		pad.output_report(&report, &PadState::default(), &mut reaction);
		assert_eq!(
			reaction.feedback,
			vec![
				Feedback::Rumble {
					low_frequency: 0x8080,
					high_frequency: 0xFFFF
				},
				Feedback::Led {
					red: 0x10,
					green: 0x20,
					blue: 0x30
				},
			]
		);

		// The empty report that stops the motors.
		let mut report = [0u8; OUTPUT_REPORT_SIZE];
		report[0] = OUTPUT_REPORT;
		let mut reaction = Reaction::default();
		pad.output_report(&report, &PadState::default(), &mut reaction);
		assert_eq!(
			reaction.feedback,
			vec![Feedback::Rumble {
				low_frequency: 0,
				high_frequency: 0
			}]
		);
	}

	#[test]
	fn trigger_effects_are_sent_once() {
		let mut pad = DualSense::new(MAC);
		let mut report = [0u8; OUTPUT_REPORT_SIZE];
		report[0] = OUTPUT_REPORT;
		let common = 1;
		report[common] = FLAG0_RIGHT_TRIGGER | FLAG0_LEFT_TRIGGER;
		report[common + 10] = 0x21;
		report[common + 11..common + 21].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
		report[common + 21] = 0x26;
		report[common + 22] = 0xAA;
		let mut reaction = Reaction::default();
		pad.output_report(&report, &PadState::default(), &mut reaction);
		assert_eq!(
			reaction.feedback,
			vec![Feedback::TriggerEffect {
				flags: 0x0C,
				type_left: 0x26,
				type_right: 0x21,
				left: [0xAA, 0, 0, 0, 0, 0, 0, 0, 0, 0],
				right: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
			}]
		);

		let mut reaction = Reaction::default();
		pad.output_report(&report, &PadState::default(), &mut reaction);
		assert!(reaction.feedback.is_empty());
	}
}
