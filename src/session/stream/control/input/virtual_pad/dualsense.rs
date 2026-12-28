//! A DualSense (PS5) pad over Bluetooth, and the reports that a wired one shares with it.
//!
//! A Bluetooth pad gets its sound in output reports 0x32 to 0x39: a sequence byte, then packets, each
//! with a type (its top bit set), a length and its data, then the CRC. The host reads the packets
//! with the output state, with the actuators' samples (3 kHz, 8-bit, stereo) and with the
//! speaker's Opus packet, which lasts as long as 32 of those samples.

use std::time::{Duration, Instant};

use super::{
	BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, TouchPoint, axis_u8, axis_u8_inverted,
	buttons, crc, scale_i16, uhid,
};
use crate::session::stream::control::input::pad_sound::{Frame, Stream};

const USB_INPUT_REPORT: u8 = 0x01;
const INPUT_REPORT: u8 = 0x31;
const INPUT_REPORT_SIZE: usize = 78;
const USB_OUTPUT_REPORT: u8 = 0x02;
const BT_OUTPUT_REPORT: u8 = 0x31;

/// The packets of an audio report.
const STATE_PACKET: u8 = 0x90;
const HAPTICS_PACKET: u8 = 0x92;
const SPEAKER_PACKET: u8 = 0x93;
const HEADSET_PACKET: u8 = 0x96;

/// How many times the actuators' samples fit in 48 kHz.
const HAPTICS_STEP: i32 = 16;

/// The frames in a speaker packet, and in the time it lasts, at 48 kHz.
const SPEAKER_FRAMES: usize = 480;
const SPEAKER_TIME: usize = 512;

const CALIBRATION_REPORT: u8 = 0x05;
const PAIRING_REPORT: u8 = 0x09;
const FIRMWARE_REPORT: u8 = 0x20;

/// The size of the input report's part that USB and Bluetooth share.
const COMMON_INPUT_SIZE: usize = 63;

/// The size of the output report's part that USB and Bluetooth share.
const COMMON_OUTPUT_SIZE: usize = 47;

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

/// The Bluetooth report descriptor of a DualSense.
const DESCRIPTOR: &[u8] = &[
	0x05, 0x01, // Usage Page (Generic Desktop)
	0x09, 0x05, // Usage (Game Pad)
	0xA1, 0x01, // Collection (Application)
	0x85, 0x01, //   Report ID (1)
	0x09, 0x30, //   Usage (X)
	0x09, 0x31, //   Usage (Y)
	0x09, 0x32, //   Usage (Z)
	0x09, 0x35, //   Usage (Rz)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x04, //   Report Count (4)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x09, 0x39, //   Usage (Hat switch)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x07, //   Logical Maximum (7)
	0x35, 0x00, //   Physical Minimum (0)
	0x46, 0x3B, 0x01, //   Physical Maximum (315)
	0x65, 0x14, //   Unit (Degrees)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x42, //   Input (Data,Var,Abs,Null State)
	0x65, 0x00, //   Unit (None)
	0x05, 0x09, //   Usage Page (Button)
	0x19, 0x01, //   Usage Minimum (1)
	0x29, 0x0E, //   Usage Maximum (14)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x75, 0x01, //   Report Size (1)
	0x95, 0x0E, //   Report Count (14)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x01, //   Input (Const)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x33, //   Usage (Rx)
	0x09, 0x34, //   Usage (Ry)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x02, //   Report Count (2)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x4D, //   Report Count (77)
	0x85, 0x31, //   Report ID (49)
	0x09, 0x31, //   Usage (0x31)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x09, 0x3B, //   Usage (0x3B)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x85, 0x32, //   Report ID (50)
	0x09, 0x32, //   Usage (0x32)
	0x95, 0x8D, //   Report Count (141)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x33, //   Report ID (51)
	0x09, 0x33, //   Usage (0x33)
	0x95, 0xCD, //   Report Count (205)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x34, //   Report ID (52)
	0x09, 0x34, //   Usage (0x34)
	0x96, 0x0D, 0x01, //   Report Count (269)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x35, //   Report ID (53)
	0x09, 0x35, //   Usage (0x35)
	0x96, 0x4D, 0x01, //   Report Count (333)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x36, //   Report ID (54)
	0x09, 0x36, //   Usage (0x36)
	0x96, 0x8D, 0x01, //   Report Count (397)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x37, //   Report ID (55)
	0x09, 0x37, //   Usage (0x37)
	0x96, 0xCD, 0x01, //   Report Count (461)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x38, //   Report ID (56)
	0x09, 0x38, //   Usage (0x38)
	0x96, 0x0D, 0x02, //   Report Count (525)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x39, //   Report ID (57)
	0x09, 0x39, //   Usage (0x39)
	0x96, 0x22, 0x02, //   Report Count (546)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x06, 0x80, 0xFF, //   Usage Page (Vendor Defined 0xFF80)
	0x85, 0x05, //   Report ID (5)
	0x09, 0x33, //   Usage (0x33)
	0x95, 0x28, //   Report Count (40)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x08, //   Report ID (8)
	0x09, 0x34, //   Usage (0x34)
	0x95, 0x2F, //   Report Count (47)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x09, //   Report ID (9)
	0x09, 0x24, //   Usage (0x24)
	0x95, 0x13, //   Report Count (19)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x20, //   Report ID (32)
	0x09, 0x26, //   Usage (0x26)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x22, //   Report ID (34)
	0x09, 0x40, //   Usage (0x40)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x80, //   Report ID (128)
	0x09, 0x28, //   Usage (0x28)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x81, //   Report ID (129)
	0x09, 0x29, //   Usage (0x29)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x82, //   Report ID (130)
	0x09, 0x2A, //   Usage (0x2A)
	0x95, 0x09, //   Report Count (9)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x83, //   Report ID (131)
	0x09, 0x2B, //   Usage (0x2B)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0xF1, //   Report ID (241)
	0x09, 0x31, //   Usage (0x31)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0xF2, //   Report ID (242)
	0x09, 0x32, //   Usage (0x32)
	0x95, 0x0F, //   Report Count (15)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0xF0, //   Report ID (240)
	0x09, 0x30, //   Usage (0x30)
	0x95, 0x3F, //   Report Count (63)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0xC0, // End Collection
];

/// Feature report 0x05: the motion sensors' calibration. The last four bytes hold the CRC.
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
	/// The actuators' last sample, from which the next one goes on.
	last_haptics: Frame,
	speaker: Option<opus::Decoder>,
}

impl DualSense {
	/// Handle the part of an output report that USB and Bluetooth share.
	fn output_state(&mut self, common: &[u8], reaction: &mut Reaction) {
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

	/// Handle the packets of an audio report.
	fn audio_report(&mut self, report: &[u8], reaction: &mut Reaction) {
		let mut rest = report.get(2..report.len().saturating_sub(4)).unwrap_or_default();
		while let [kind @ 0x80..=0xFF, length, after @ ..] = rest {
			let Some((data, next)) = after.split_at_checked(usize::from(*length)) else {
				return;
			};
			match *kind {
				STATE_PACKET => {
					if let Some(common) = data.get(..COMMON_OUTPUT_SIZE) {
						self.output_state(common, reaction);
					}
				},
				HAPTICS_PACKET => reaction.feedback.push(Feedback::Sound {
					stream: Stream::Haptics,
					frames: self.haptics(data),
				}),
				SPEAKER_PACKET | HEADSET_PACKET => {
					if let Some(frames) = self.speaker(data) {
						reaction.feedback.push(Feedback::Sound {
							stream: Stream::Speaker,
							frames,
						});
					}
				},
				_ => {},
			}
			rest = next;
		}
	}

	/// The actuators' samples at 48 kHz.
	fn haptics(&mut self, data: &[u8]) -> Vec<Frame> {
		let mut frames = Vec::with_capacity(data.len() / 2 * HAPTICS_STEP as usize);
		for sample in data.as_chunks::<2>().0 {
			let next = sample.map(|value| i16::from(value as i8) * 256);
			let last = std::mem::replace(&mut self.last_haptics, next);
			frames.extend((1..=HAPTICS_STEP).map(|step| {
				[0, 1].map(|side| {
					let (from, to) = (i32::from(last[side]), i32::from(next[side]));
					(from + (to - from) * step / HAPTICS_STEP) as i16
				})
			}));
		}
		frames
	}

	/// The speaker's sound at 48 kHz, stretched over the time of its report.
	fn speaker(&mut self, packet: &[u8]) -> Option<Vec<Frame>> {
		if self.speaker.is_none() {
			self.speaker = opus::Decoder::new(48_000, opus::Channels::Stereo)
				.map_err(|e| tracing::warn!("Failed to create a decoder for a pad's speaker: {e}"))
				.ok();
		}
		let mut decoded = [[0i16; 2]; SPEAKER_FRAMES];
		let count = self
			.speaker
			.as_mut()?
			.decode(packet, decoded.as_flattened_mut(), false)
			.map_err(|e| tracing::debug!("A pad's speaker packet does not decode: {e}"))
			.ok()?;
		if count != SPEAKER_FRAMES {
			return None;
		}
		Some(
			(0..SPEAKER_TIME)
				.map(|index| {
					let at = index * SPEAKER_FRAMES;
					let (whole, part) = (at / SPEAKER_TIME, (at % SPEAKER_TIME) as i32);
					let next = decoded[(whole + 1).min(SPEAKER_FRAMES - 1)];
					[0, 1].map(|side| {
						let from = i32::from(decoded[whole][side]);
						(from + (i32::from(next[side]) - from) * part / SPEAKER_TIME as i32) as i16
					})
				})
				.collect(),
		)
	}

	pub fn new(mac: [u8; 6]) -> Self {
		Self {
			mac,
			sequence: 0,
			start: Instant::now(),
			last_left_effect: None,
			last_right_effect: None,
			last_sound: None,
			last_haptics: [0, 0],
			speaker: None,
		}
	}

	/// The part of the input report that USB and Bluetooth share.
	fn input_state(&mut self, state: &PadState) -> [u8; COMMON_INPUT_SIZE] {
		self.sequence = if self.sequence >= 254 { 0 } else { self.sequence + 1 };
		// The sensor timestamp counts in units of 1/3 µs.
		let timestamp = (self.start.elapsed().as_nanos() / 333) as u32;

		let mut common = [0u8; COMMON_INPUT_SIZE];
		common[0] = axis_u8(state.left_stick.0);
		common[1] = axis_u8_inverted(state.left_stick.1);
		common[2] = axis_u8(state.right_stick.0);
		common[3] = axis_u8_inverted(state.right_stick.1);
		common[4] = state.left_trigger;
		common[5] = state.right_trigger;
		common[6] = self.sequence;
		common[7] = buttons0(state);
		common[8] = buttons1(state);
		for (flag, bit) in [(buttons::HOME, 0x01), (buttons::TOUCHPAD, 0x02), (buttons::MISC, 0x04)] {
			if state.pressed(flag) {
				common[9] |= bit;
			}
		}
		write_motion(&mut common, 15, state, GYRO_SCALE, ACCEL_SCALE);
		common[27..31].copy_from_slice(&timestamp.to_le_bytes());
		common[32..36].copy_from_slice(&touch_point(&state.touch[0], TOUCHPAD_HEIGHT));
		common[36..40].copy_from_slice(&touch_point(&state.touch[1], TOUCHPAD_HEIGHT));
		common[52] = battery_byte(state);
		common[53] = 0x0C;
		common
	}

	/// The input report of a wired pad.
	pub fn usb_input_report(&mut self, state: &PadState) -> [u8; 1 + COMMON_INPUT_SIZE] {
		let mut report = [USB_INPUT_REPORT; 1 + COMMON_INPUT_SIZE];
		report[1..].copy_from_slice(&self.input_state(state));
		report
	}

	/// A feature report, without the CRC that Bluetooth needs.
	pub fn feature(&self, number: u8) -> Option<Vec<u8>> {
		match number {
			CALIBRATION_REPORT => Some(CALIBRATION.to_vec()),
			PAIRING_REPORT => {
				let mut report = PAIRING.to_vec();
				for (i, byte) in self.mac.iter().rev().enumerate() {
					report[1 + i] = *byte;
				}
				Some(report)
			},
			FIRMWARE_REPORT => Some(FIRMWARE.to_vec()),
			_ => None,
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

/// The reply to a feature report request of a PlayStation pad over Bluetooth: `report` with the
/// CRC in its last four bytes.
pub(super) fn signed_feature(mut report: Vec<u8>) -> Vec<u8> {
	crc::sign(crc::FEATURE_SEED, &mut report);
	report
}

impl Profile for DualSense {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_BLUETOOTH,
			vendor: 0x054C,
			product: 0x0CE6,
			// A DualSense on Bluetooth. SDL's evdev mappings know the pad by this version (the
			// driver reports it as 0x8100).
			version: 0x0100,
			descriptor: DESCRIPTOR,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		let mut report = vec![0u8; INPUT_REPORT_SIZE];
		report[0] = INPUT_REPORT;
		report[2..2 + COMMON_INPUT_SIZE].copy_from_slice(&self.input_state(state));
		crc::sign(crc::INPUT_SEED, &mut report);
		report
	}

	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		self.feature(number).map(signed_feature)
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		let offset = match report.first() {
			Some(&USB_OUTPUT_REPORT) => 1,
			// The kernel puts a tag byte after the sequence byte and leaves the "HID" bit (0x02)
			// clear; SDL sets that bit and has no tag.
			Some(&BT_OUTPUT_REPORT) if report.len() > 1 => {
				if report[1] & 0x02 != 0 {
					2
				} else {
					3
				}
			},
			Some(0x32..=0x39) => return self.audio_report(report, reaction),
			_ => {
				tracing::trace!("Unhandled DualSense output report: {report:02x?}");
				return;
			},
		};
		if let Some(common) = report.get(offset..offset + COMMON_OUTPUT_SIZE) {
			self.output_state(common, reaction);
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(Duration::from_millis(10))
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
			&report[2..13],
			&[0xFF, 0x00, 0x00, 0xFF, 0x40, 0x00, 0x01, 0xA1, 0x25, 0x07, 0x00]
		);
		// Gyro 90 * 20 = 1800, -45 * 20 = -900, 0.5 * 20 = 10; accel 1 g = 10000.
		assert_eq!(
			&report[17..29],
			&[0x08, 0x07, 0x7C, 0xFC, 0x0A, 0x00, 0x00, 0x00, 0x10, 0x27, 0xF0, 0xD8]
		);
		// x = 1919 = 0x77F, y = 1079 = 0x437.
		assert_eq!(&report[34..38], &[0x05, 0x7F, 0x77, 0x43]);
		assert_eq!(report[54], 0x15);
	}

	#[test]
	fn a_wired_pad_sends_the_same_state() {
		let state = PadState {
			buttons: buttons::A | buttons::MISC,
			left_stick: (32767, 32767),
			gyro: [90.0, -45.0, 0.5],
			..PadState::default()
		};
		let bluetooth = DualSense::new(MAC).input_report(&state);
		let usb = DualSense::new(MAC).usb_input_report(&state);
		assert_eq!(usb[0], USB_INPUT_REPORT);
		// All but the timestamp.
		assert_eq!(usb[1..28], bluetooth[2..29]);
		assert_eq!(usb[32..], bluetooth[33..65]);
	}

	#[test]
	fn feature_reports() {
		let mut pad = DualSense::new(MAC);
		let pairing = pad.feature_report(PAIRING_REPORT).unwrap();
		assert_eq!(&pairing[0..8], &[0x09, 0x00, 0x02, 0x33, 0x22, 0x11, 0x00, 0x08]);
		assert!(crc::check(crc::FEATURE_SEED, &pairing));
		let calibration = pad.feature_report(CALIBRATION_REPORT).unwrap();
		assert_eq!(calibration.len(), 41);
		assert_eq!(&calibration[..37], &CALIBRATION[..37]);
		assert!(crc::check(crc::FEATURE_SEED, &calibration));
		assert_eq!(pad.feature_report(FIRMWARE_REPORT).unwrap().len(), 64);
		assert_eq!(pad.feature_report(0x22), None);
	}

	/// An output report from the kernel over Bluetooth: 0x31, sequence, tag 0x10, common part.
	fn kernel_report(common: &[u8]) -> Vec<u8> {
		let mut report = vec![0u8; 78];
		report[0] = 0x31;
		report[1] = 0x30;
		report[2] = 0x10;
		report[3..3 + common.len()].copy_from_slice(common);
		crc::sign(crc::OUTPUT_SEED, &mut report);
		report
	}

	#[test]
	fn parses_rumble_and_lightbar() {
		let mut pad = DualSense::new(MAC);
		let mut common = [0u8; 47];
		common[0] = FLAG0_RUMBLE | 0x02;
		common[1] = FLAG1_LIGHTBAR;
		common[2] = 0xFF; // right (high frequency)
		common[3] = 0x80; // left (low frequency)
		common[44..47].copy_from_slice(&[0x10, 0x20, 0x30]);
		let mut reaction = Reaction::default();
		pad.output_report(&kernel_report(&common), &PadState::default(), &mut reaction);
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

		// USB layout, and the empty report that stops the motors.
		let mut usb = vec![0u8; 48];
		usb[0] = 0x02;
		let mut reaction = Reaction::default();
		pad.output_report(&usb, &PadState::default(), &mut reaction);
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
		// SDL's layout: 0x31, 0x02 (HID bit), common part.
		let mut report = vec![0u8; 78];
		report[0] = 0x31;
		report[1] = 0x02;
		let common = 2;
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

	#[test]
	fn audio_report() {
		let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
		let mut tone = [[0i16; 2]; SPEAKER_FRAMES];
		for (index, frame) in tone.iter_mut().enumerate() {
			*frame = [((index as f32 * 0.1).sin() * 8000.0) as i16, 0];
		}
		let mut opus = [0u8; 200];
		encoder.set_vbr(false).unwrap();
		encoder.set_bitrate(opus::Bitrate::Bits(160_000)).unwrap();
		let length = encoder.encode(tone.as_flattened(), &mut opus).unwrap();
		assert_eq!(length, 200);

		let mut report = vec![0x36, 0x10, 0x91, 7, 0xFE, 0, 0, 0, 0, 0, 0, STATE_PACKET, 63];
		let mut state = [0u8; 63];
		(state[0], state[5]) = (0x20, 100);
		report.extend(state);
		report.extend([HAPTICS_PACKET, 64]);
		report.extend([[64u8, 0x80]; 32].as_flattened());
		report.extend([SPEAKER_PACKET, 200]);
		report.extend(opus);
		report.resize(398, 0);

		let mut reaction = Reaction::default();
		DualSense::new(MAC).output_report(&report, &PadState::default(), &mut reaction);
		let [
			Feedback::SoundControl([0x20, 0, 0, 100, 0, 0, 0, 0]),
			Feedback::Sound {
				stream: Stream::Haptics,
				frames: haptics,
			},
			Feedback::Sound {
				stream: Stream::Speaker,
				frames: speaker,
			},
		] = &reaction.feedback[..]
		else {
			panic!("{:?}", reaction.feedback);
		};
		assert_eq!((haptics.len(), speaker.len()), (SPEAKER_TIME, SPEAKER_TIME));
		assert_eq!((haptics[0], haptics[511]), ([1024, -2048], [16384, -32768]));
		assert!(speaker.iter().any(|frame| frame[0] > 4000));

		// A length past the end.
		let mut reaction = Reaction::default();
		DualSense::new(MAC).output_report(
			&[0x36, 0, 0x92, 64, 1, 2, 3, 4, 5, 6],
			&PadState::default(),
			&mut reaction,
		);
		assert_eq!(reaction, Reaction::default());
	}
}
