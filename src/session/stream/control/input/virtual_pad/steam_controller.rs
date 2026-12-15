//! A Steam Controller (the 2026 model) on USB.
//!
//! The pad sends its state in input report 0x42 and its battery in input report 0x43. Steam and
//! SDL send commands in feature report 1 (the command byte, a length, then the data) and read the
//! answer from the same report; rumble comes in output report 0x80. No kernel driver binds the
//! pad: only programs that open its `hidraw` node (Steam, SDL) see it.

use std::time::{Duration, Instant};

use super::{
	BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, STEAM_HAPTIC_REPORT_MAX,
	STEAM_SETTINGS_TRIPLES_MAX, TouchPoint, buttons, scale_i16,
};

const STATE_REPORT: u8 = 0x42;
const BATTERY_REPORT: u8 = 0x43;
const COMMAND_REPORT: u8 = 0x01;
const RUMBLE_REPORT: u8 = 0x80;
/// The last haptic output report (a haptic script).
const LAST_HAPTIC_REPORT: u8 = 0x85;

/// The size of every report, report ID included.
const REPORT_SIZE: usize = 64;

// Commands in the command report.
const GET_ATTRIBUTES: u8 = 0x83;
const GET_STRING_ATTRIBUTE: u8 = 0xAE;
const SET_SETTINGS_VALUES: u8 = 0x87;
const LOAD_DEFAULT_SETTINGS: u8 = 0x8E;

// Attributes (tag, then a little-endian `u32`).
const ATTRIBUTE_UNIQUE_ID: u8 = 0;
const ATTRIBUTE_PRODUCT_ID: u8 = 1;
const ATTRIBUTE_CAPABILITIES: u8 = 2;
const ATTRIBUTE_FIRMWARE_BUILD_TIME: u8 = 4;
const ATTRIBUTE_BOARD_REVISION: u8 = 9;

const PRODUCT_ID: u32 = 0x1302;
/// A firmware build time (Unix time) of a recent firmware.
const FIRMWARE_BUILD_TIME: u32 = 0x6800_0000;

// The state report's button bits.
const BUTTON_A: u32 = 0x0000_0001;
const BUTTON_B: u32 = 0x0000_0002;
const BUTTON_X: u32 = 0x0000_0004;
const BUTTON_Y: u32 = 0x0000_0008;
const BUTTON_QUICK_ACCESS: u32 = 0x0000_0010;
const BUTTON_RIGHT_STICK: u32 = 0x0000_0020;
const BUTTON_VIEW: u32 = 0x0000_0040;
const BUTTON_R4: u32 = 0x0000_0080;
const BUTTON_R5: u32 = 0x0000_0100;
const BUTTON_RIGHT_SHOULDER: u32 = 0x0000_0200;
const BUTTON_DPAD_DOWN: u32 = 0x0000_0400;
const BUTTON_DPAD_RIGHT: u32 = 0x0000_0800;
const BUTTON_DPAD_LEFT: u32 = 0x0000_1000;
const BUTTON_DPAD_UP: u32 = 0x0000_2000;
const BUTTON_MENU: u32 = 0x0000_4000;
const BUTTON_LEFT_STICK: u32 = 0x0000_8000;
const BUTTON_STEAM: u32 = 0x0001_0000;
const BUTTON_L4: u32 = 0x0002_0000;
const BUTTON_L5: u32 = 0x0004_0000;
const BUTTON_LEFT_SHOULDER: u32 = 0x0008_0000;
const LEFT_TOUCHPAD_TOUCH: u32 = 0x0200_0000;
const RIGHT_TOUCHPAD_TOUCH: u32 = 0x0020_0000;
const RIGHT_TOUCHPAD_CLICK: u32 = 0x0040_0000;
const RIGHT_TRIGGER_CLICK: u32 = 0x0080_0000;
const LEFT_TRIGGER_CLICK: u32 = 0x0800_0000;

/// Moonlight's buttons and the pad's. Moonlight's Back and Start are the pad's left and right
/// center buttons, its Misc button the Quick Access button, and its paddles the back buttons
/// (paddles 1 and 3 on the right, 2 and 4 on the left, upper first).
const BUTTON_MAP: &[(u32, u32)] = &[
	(buttons::A, BUTTON_A),
	(buttons::B, BUTTON_B),
	(buttons::X, BUTTON_X),
	(buttons::Y, BUTTON_Y),
	(buttons::LEFT_SHOULDER, BUTTON_LEFT_SHOULDER),
	(buttons::RIGHT_SHOULDER, BUTTON_RIGHT_SHOULDER),
	(buttons::BACK, BUTTON_MENU),
	(buttons::START, BUTTON_VIEW),
	(buttons::HOME, BUTTON_STEAM),
	(buttons::MISC, BUTTON_QUICK_ACCESS),
	(buttons::LEFT_STICK, BUTTON_LEFT_STICK),
	(buttons::RIGHT_STICK, BUTTON_RIGHT_STICK),
	(buttons::UP, BUTTON_DPAD_UP),
	(buttons::DOWN, BUTTON_DPAD_DOWN),
	(buttons::LEFT, BUTTON_DPAD_LEFT),
	(buttons::RIGHT, BUTTON_DPAD_RIGHT),
	(buttons::TOUCHPAD, RIGHT_TOUCHPAD_CLICK),
	(buttons::RIGHT_PAD_CLICK, RIGHT_TOUCHPAD_CLICK),
	(buttons::LEFT_TRIGGER_CLICK, LEFT_TRIGGER_CLICK),
	(buttons::RIGHT_TRIGGER_CLICK, RIGHT_TRIGGER_CLICK),
	(buttons::PADDLE1, BUTTON_R4),
	(buttons::PADDLE2, BUTTON_L4),
	(buttons::PADDLE3, BUTTON_R5),
	(buttons::PADDLE4, BUTTON_L5),
];

/// Gyroscope units per degree per second (2000 degrees per second over 32768), and
/// accelerometer units per m/s² (2 g over 32768).
const GYRO_SCALE: f32 = 32768.0 / 2000.0;
const ACCEL_SCALE: f32 = 16384.0 / GRAVITY;

// The battery report's charge states.
const CHARGE_DISCHARGING: u8 = 1;
const CHARGE_CHARGING: u8 = 2;
const CHARGE_DONE: u8 = 4;

/// The report descriptor: vendor-defined 63-byte reports. Input 0x42 (state) and 0x43
/// (battery), feature 1 (commands), output 0x80 to 0x85 (haptics).
const DESCRIPTOR: &[u8] = &[
	0x06, 0x00, 0xFF, // Usage Page (Vendor Defined 0xFF00)
	0x09, 0x01, // Usage (0x01)
	0xA1, 0x01, // Collection (Application)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x3F, //   Report Count (63)
	0x85, 0x42, //   Report ID (0x42)
	0x09, 0x02, //   Usage (0x02)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x85, 0x43, //   Report ID (0x43)
	0x09, 0x03, //   Usage (0x03)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x85, 0x01, //   Report ID (1)
	0x09, 0x04, //   Usage (0x04)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x80, //   Report ID (0x80)
	0x09, 0x05, //   Usage (0x05)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x81, //   Report ID (0x81)
	0x09, 0x06, //   Usage (0x06)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x82, //   Report ID (0x82)
	0x09, 0x07, //   Usage (0x07)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x83, //   Report ID (0x83)
	0x09, 0x08, //   Usage (0x08)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x84, //   Report ID (0x84)
	0x09, 0x09, //   Usage (0x09)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x85, //   Report ID (0x85)
	0x09, 0x0A, //   Usage (0x0A)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0xC0, // End Collection
];

pub(super) struct SteamController {
	mac: [u8; 6],
	sequence: u8,
	/// The IMU's clock starts when the pad does.
	start: Instant,
	/// The last command in the command report, whose answer the next read of that report gets.
	command: Vec<u8>,
	last_rumble: Option<(u16, u16)>,
}

impl SteamController {
	pub fn new(mac: [u8; 6]) -> Self {
		Self {
			mac,
			sequence: 0,
			start: Instant::now(),
			command: Vec::new(),
			last_rumble: None,
		}
	}

	/// The serial number, the same for the same pad index (Steam keeps its settings by it). Steam
	/// accepts serials that start with "FX" (others, such as "MS22330000", it replaces with one
	/// ID for every pad of the same kind). It still calls the board serial invalid, which does not
	/// stop it from using the pad.
	fn serial(&self) -> String {
		format!(
			"FX{:02X}{:02X}{:02X}{:02X}",
			self.mac[2], self.mac[3], self.mac[4], self.mac[5]
		)
	}

	/// The answer to the last command: report 1, the command byte, the length, the data.
	fn answer(&self) -> Vec<u8> {
		let mut report = vec![COMMAND_REPORT];
		match self.command.first() {
			Some(&GET_ATTRIBUTES) => {
				let unique_id = u32::from_be_bytes([self.mac[2], self.mac[3], self.mac[4], self.mac[5]]);
				let attributes = [
					(ATTRIBUTE_UNIQUE_ID, unique_id),
					(ATTRIBUTE_PRODUCT_ID, PRODUCT_ID),
					(ATTRIBUTE_CAPABILITIES, 0),
					(ATTRIBUTE_FIRMWARE_BUILD_TIME, FIRMWARE_BUILD_TIME),
					(ATTRIBUTE_BOARD_REVISION, 0),
				];
				report.extend([GET_ATTRIBUTES, (attributes.len() * 5) as u8]);
				for (tag, value) in attributes {
					report.push(tag);
					report.extend(value.to_le_bytes());
				}
			},
			Some(&GET_STRING_ATTRIBUTE) => {
				// The data is the length of the buffer, then the attribute (board or unit serial).
				let attribute = self.command.get(2).copied().unwrap_or(0);
				let serial = self.serial();
				report.extend([GET_STRING_ATTRIBUTE, serial.len() as u8 + 1, attribute]);
				report.extend(serial.as_bytes());
			},
			// Settings and other commands: an empty answer.
			Some(&command) => report.extend([command, 0]),
			None => {},
		}
		report.resize(REPORT_SIZE, 0);
		report
	}
}

/// A settings command (command, length, data) as writes for a client that applies them to its
/// real pad: (register, low, high) triples in chunks, or a reset to the defaults.
fn settings_writes(command: &[u8], reaction: &mut Reaction) {
	match command {
		[SET_SETTINGS_VALUES, length, data @ ..] => {
			let data = &data[..usize::from(*length).min(data.len())];
			let triples: Vec<[u8; 3]> = data.as_chunks::<3>().0.to_vec();
			for chunk in triples.chunks(STEAM_SETTINGS_TRIPLES_MAX) {
				reaction.feedback.push(Feedback::SteamSettings {
					command: SET_SETTINGS_VALUES,
					triples: chunk.to_vec(),
				});
			}
		},
		[LOAD_DEFAULT_SETTINGS, ..] => reaction.feedback.push(Feedback::SteamSettings {
			command: LOAD_DEFAULT_SETTINGS,
			triples: Vec::new(),
		}),
		_ => {},
	}
}

impl Profile for SteamController {
	fn identity(&self) -> Identity {
		Identity {
			bus: super::uhid::BUS_USB,
			vendor: 0x28DE,
			product: PRODUCT_ID,
			version: 0x0100,
			descriptor: DESCRIPTOR,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		let mut report = vec![0u8; REPORT_SIZE];
		report[0] = STATE_REPORT;
		report[1] = self.sequence;
		self.sequence = self.sequence.wrapping_add(1);

		let mut pad_buttons = BUTTON_MAP
			.iter()
			.filter(|(moonlight, _)| state.pressed(*moonlight))
			.fold(0, |bits, (_, pad)| bits | pad);
		if state.left_trigger == u8::MAX {
			pad_buttons |= LEFT_TRIGGER_CLICK;
		}
		if state.right_trigger == u8::MAX {
			pad_buttons |= RIGHT_TRIGGER_CLICK;
		}

		// Touch point 0 is the right trackpad (the one that moves the mouse in Steam), point 1 the
		// left one: X, Y and pressure.
		let trackpad = |touch: TouchPoint| {
			if !touch.active {
				return [0, 0, 0];
			}
			let x = ((touch.x - 0.5) * 65536.0).round().clamp(-32768.0, 32767.0) as i16;
			let y = ((0.5 - touch.y) * 65536.0).round().clamp(-32768.0, 32767.0) as i16;
			[x, y, i16::MAX]
		};
		if state.touch[0].active {
			pad_buttons |= RIGHT_TOUCHPAD_TOUCH;
		}
		if state.touch[1].active {
			pad_buttons |= LEFT_TOUCHPAD_TOUCH;
		}

		let trigger = |value: u8| ((u32::from(value) * 32767 + 127) / 255) as i16;
		let mut fields: Vec<u8> = Vec::with_capacity(44);
		fields.extend(pad_buttons.to_le_bytes());
		for value in [
			trigger(state.left_trigger),
			trigger(state.right_trigger),
			state.left_stick.0,
			state.left_stick.1,
			state.right_stick.0,
			state.right_stick.1,
		]
		.into_iter()
		.chain(trackpad(state.touch[1]))
		.chain(trackpad(state.touch[0]))
		{
			fields.extend(value.to_le_bytes());
		}

		// The IMU: a microsecond clock, then acceleration and angular speed. The pad's axes are
		// X, then -Z and Y of the SDL axes.
		let timestamp = self.start.elapsed().as_micros() as u32;
		fields.extend(timestamp.to_le_bytes());
		let [ax, ay, az] = state.accel;
		let [gx, gy, gz] = state.gyro;
		for value in [
			scale_i16(ax, ACCEL_SCALE),
			scale_i16(-az, ACCEL_SCALE),
			scale_i16(ay, ACCEL_SCALE),
			scale_i16(gx, GYRO_SCALE),
			scale_i16(-gz, GYRO_SCALE),
			scale_i16(gy, GYRO_SCALE),
		] {
			fields.extend(value.to_le_bytes());
		}
		report[2..2 + fields.len()].copy_from_slice(&fields);
		report
	}

	fn battery_report(&self, state: &PadState) -> Option<Vec<u8>> {
		let mut report = vec![0u8; REPORT_SIZE];
		report[0] = BATTERY_REPORT;
		report[1] = match state.battery_state {
			BatteryState::Discharging => CHARGE_DISCHARGING,
			BatteryState::Charging => CHARGE_CHARGING,
			BatteryState::Full => CHARGE_DONE,
		};
		report[2] = state.battery_percent.min(100);
		Some(report)
	}

	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		(number == COMMAND_REPORT).then(|| self.answer())
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		// A client may play the haptic reports on its real pad; each goes to it as it is.
		if let Some(&(RUMBLE_REPORT..=LAST_HAPTIC_REPORT)) = report.first() {
			let length = report.len().min(STEAM_HAPTIC_REPORT_MAX);
			reaction.feedback.push(Feedback::SteamHaptic(report[..length].to_vec()));
		}
		match report.first() {
			Some(&COMMAND_REPORT) => {
				self.command = report[1..].to_vec();
				settings_writes(&self.command, reaction);
			},
			// Report ID, type, intensity (u16), then speed (u16) and gain of the left and the
			// right motor.
			Some(&RUMBLE_REPORT) if report.len() >= 10 => {
				let left = u16::from_le_bytes([report[4], report[5]]);
				let right = u16::from_le_bytes([report[7], report[8]]);
				if self.last_rumble != Some((left, right)) {
					self.last_rumble = Some((left, right));
					reaction.feedback.push(Feedback::Rumble {
						low_frequency: left,
						high_frequency: right,
					});
				}
			},
			// Haptic pulses and effects (trackpad clicks): only a client that plays the reports.
			_ => {},
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(Duration::from_millis(10))
	}

	fn battery_period(&self) -> Option<Duration> {
		Some(Duration::from_secs(5))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x01, 0x00];

	fn i16_at(report: &[u8], offset: usize) -> i16 {
		i16::from_le_bytes([report[offset], report[offset + 1]])
	}

	#[test]
	fn state_report_layout() {
		let mut pad = SteamController::new(MAC);
		let state = PadState {
			buttons: buttons::A | buttons::BACK | buttons::START | buttons::UP | buttons::PADDLE1 | buttons::PADDLE4,
			left_trigger: 255,
			right_trigger: 128,
			left_stick: (16384, -16384),
			right_stick: (-32768, 32767),
			accel: [0.0, GRAVITY, 0.0],
			gyro: [90.0, 0.0, -45.0],
			..Default::default()
		};
		let report = pad.input_report(&state);
		assert_eq!(report.len(), REPORT_SIZE);
		assert_eq!(report[0], 0x42);
		assert_eq!(report[1], 0);
		// A | Menu | View | Up | R4 | L5 | left trigger click.
		assert_eq!(&report[2..6], &0x0804_60C1u32.to_le_bytes());
		assert_eq!(i16_at(&report, 6), 32767);
		assert_eq!(i16_at(&report, 8), 16448);
		assert_eq!(i16_at(&report, 10), 16384);
		assert_eq!(i16_at(&report, 12), -16384);
		assert_eq!(i16_at(&report, 14), -32768);
		assert_eq!(i16_at(&report, 16), 32767);
		// No trackpad touch.
		assert_eq!(&report[18..30], &[0; 12]);
		// Accel X, Y (= -Z of SDL), Z (= Y of SDL: 1 g = 16384).
		assert_eq!(&report[34..40], &[0, 0, 0, 0, 0x00, 0x40]);
		// Gyro X = 90 * 16.384 = 1475, Y = 45 * 16.384 = 737, Z = 0.
		assert_eq!(i16_at(&report, 40), 1475);
		assert_eq!(i16_at(&report, 42), 737);
		assert_eq!(i16_at(&report, 44), 0);
		assert_eq!(&report[46..], &[0; 18]);
		// The sequence number counts the reports.
		assert_eq!(pad.input_report(&state)[1], 1);
	}

	#[test]
	fn touch_is_the_right_trackpad() {
		let mut pad = SteamController::new(MAC);
		let mut state = PadState::default();
		state.touch[0] = TouchPoint {
			id: 1,
			active: true,
			x: 0.75,
			y: 0.25,
		};
		let report = pad.input_report(&state);
		assert_eq!(&report[2..6], &RIGHT_TOUCHPAD_TOUCH.to_le_bytes());
		// The left trackpad is free; the right one has the touch.
		assert_eq!(&report[18..24], &[0; 6]);
		assert_eq!(i16_at(&report, 24), 16384);
		assert_eq!(i16_at(&report, 26), 16384);
		assert_eq!(i16_at(&report, 28), 32767);

		// Point 1 is the left trackpad.
		state.touch[1] = TouchPoint {
			id: 2,
			active: true,
			x: 0.0,
			y: 1.0,
		};
		let report = pad.input_report(&state);
		assert_eq!(
			&report[2..6],
			&(RIGHT_TOUCHPAD_TOUCH | LEFT_TOUCHPAD_TOUCH).to_le_bytes()
		);
		assert_eq!(i16_at(&report, 18), -32768);
		assert_eq!(i16_at(&report, 20), -32768);
		assert_eq!(i16_at(&report, 22), 32767);
	}

	#[test]
	fn commands_and_answers() {
		let mut pad = SteamController::new(MAC);
		let state = PadState::default();
		let mut reaction = Reaction::default();

		pad.output_report(&[0x01, 0x83, 0x00], &state, &mut reaction);
		let answer = pad.feature_report(1).unwrap();
		assert_eq!(answer.len(), REPORT_SIZE);
		assert_eq!(&answer[..3], &[0x01, 0x83, 25]);
		// Unique ID from the address, then the product ID.
		assert_eq!(
			&answer[3..13],
			&[0x00, 0x00, 0x01, 0x33, 0x22, 0x01, 0x02, 0x13, 0x00, 0x00]
		);

		pad.output_report(&[0x01, 0xAE, 0x15, 0x01], &state, &mut reaction);
		let answer = pad.feature_report(1).unwrap();
		assert_eq!(&answer[..4], &[0x01, 0xAE, 11, 0x01]);
		assert_eq!(&answer[4..14], b"FX22330100");

		pad.output_report(&[0x01, 0x87, 0x03, 0x30, 0x18, 0x00], &state, &mut reaction);
		assert_eq!(&pad.feature_report(1).unwrap()[..3], &[0x01, 0x87, 0x00]);
		assert_eq!(pad.feature_report(2), None);
		// The settings write goes to a client that applies it to its real pad.
		assert_eq!(
			reaction.feedback,
			[Feedback::SteamSettings {
				command: 0x87,
				triples: vec![[0x30, 0x18, 0x00]]
			}]
		);
	}

	#[test]
	fn a_long_settings_write_comes_in_chunks() {
		let mut pad = SteamController::new(MAC);
		let mut reaction = Reaction::default();
		let mut command = vec![0x01, 0x87, 30];
		command.extend((0..30).map(|byte| byte as u8));
		pad.output_report(&command, &PadState::default(), &mut reaction);
		let counts: Vec<usize> = reaction
			.feedback
			.iter()
			.map(|feedback| match feedback {
				Feedback::SteamSettings { triples, .. } => triples.len(),
				_ => 0,
			})
			.collect();
		assert_eq!(counts, [9, 1]);
		pad.output_report(&[0x01, 0x8E, 0x00], &PadState::default(), &mut reaction);
		assert_eq!(
			reaction.feedback.last(),
			Some(&Feedback::SteamSettings {
				command: 0x8E,
				triples: Vec::new()
			})
		);
	}

	#[test]
	fn rumble() {
		let mut pad = SteamController::new(MAC);
		let state = PadState::default();
		let mut reaction = Reaction::default();
		let report = [0x80, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0xFF, 0xFF, 0x00];
		pad.output_report(&report, &state, &mut reaction);
		// The same strengths again are not sent twice.
		pad.output_report(&report, &state, &mut reaction);
		// Each report also goes as it is to a client that plays them, every time: Steam sends the
		// same report again to keep a buzz going.
		assert_eq!(
			reaction.feedback,
			[
				Feedback::SteamHaptic(report.to_vec()),
				Feedback::Rumble {
					low_frequency: 0x8000,
					high_frequency: 0xFFFF
				},
				Feedback::SteamHaptic(report.to_vec()),
			]
		);
		// A haptic pulse is only for such a client.
		let pulse = [0x81, 0x00, 0x10, 0x00, 0x10, 0x00, 0x01, 0x00];
		pad.output_report(&pulse, &state, &mut reaction);
		assert_eq!(reaction.feedback.last(), Some(&Feedback::SteamHaptic(pulse.to_vec())));
		assert_eq!(reaction.feedback.len(), 4);
	}

	#[test]
	fn battery() {
		let pad = SteamController::new(MAC);
		let state = PadState {
			battery_state: BatteryState::Charging,
			battery_percent: 42,
			..Default::default()
		};
		assert_eq!(&pad.battery_report(&state).unwrap()[..3], &[0x43, 2, 42]);
	}
}
