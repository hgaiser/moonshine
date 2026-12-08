//! A DualShock 4 (PS4) pad over Bluetooth.

use std::time::{Duration, Instant};

use super::dualsense::{buttons0, buttons1, signed_feature, touch_point, write_motion};
use super::{
	BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, axis_u8, axis_u8_inverted, buttons, crc,
	uhid,
};

const INPUT_REPORT: u8 = 0x11;
const INPUT_REPORT_SIZE: usize = 78;
const USB_OUTPUT_REPORT: u8 = 0x05;
const BT_OUTPUT_REPORT: u8 = 0x11;

const USB_CALIBRATION_REPORT: u8 = 0x02;
const CALIBRATION_REPORT: u8 = 0x05;
const PAIRING_REPORT: u8 = 0x12;
const FIRMWARE_REPORT: u8 = 0xA3;

const FLAG0_RUMBLE: u8 = 0x01;
const FLAG0_LIGHTBAR: u8 = 0x02;
/// The output report's hardware control byte: the report carries a CRC.
const HW_CONTROL_CRC: u8 = 0x40;

/// Gyroscope units per degree per second and accelerometer units per g: a real pad's units, which
/// programs that ignore the calibration assume. The calibration below says the same.
const GYRO_SCALE: f32 = 16.0;
const ACCEL_SCALE: f32 = 8192.0 / GRAVITY;

/// The touchpad's height (its width is the DualSense's).
const TOUCHPAD_HEIGHT: f32 = 942.0;

/// The Bluetooth report descriptor of a DualShock 4.
const DESCRIPTOR: &[u8] = &[
	0x05, 0x01, // Usage Page (Generic Desktop)
	0x09, 0x05, // Usage (Game Pad)
	0xA1, 0x01, // Collection (Application)
	0x85, 0x11, //   Report ID (17)
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x20, //   Usage (0x20)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x02, //   Report Count (2)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x30, //   Usage (X)
	0x09, 0x31, //   Usage (Y)
	0x09, 0x32, //   Usage (Z)
	0x09, 0x35, //   Usage (Rz)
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
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x21, //   Usage (0x21)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x33, //   Usage (Rx)
	0x09, 0x34, //   Usage (Ry)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x02, //   Report Count (2)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x22, //   Usage (0x22)
	0x95, 0x42, //   Report Count (66)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x85, 0x11, //   Report ID (17)
	0x09, 0x23, //   Usage (0x23)
	0x95, 0x4D, //   Report Count (77)
	0x91, 0x02, //   Output (Data,Var,Abs)
	0x85, 0x05, //   Report ID (5)
	0x09, 0x24, //   Usage (0x24)
	0x95, 0x28, //   Report Count (40)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0x12, //   Report ID (18)
	0x09, 0x25, //   Usage (0x25)
	0x95, 0x0F, //   Report Count (15)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x85, 0xA3, //   Report ID (163)
	0x09, 0x26, //   Usage (0x26)
	0x95, 0x30, //   Report Count (48)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0xC0, // End Collection
];

/// Feature report 0x05: the motion sensors' calibration, in the Bluetooth order (the three gyro
/// "plus" values, then the three "minus" values). The last four bytes hold the CRC.
///
/// Gyro: (500 + 500) degrees per second over 8000 - (-8000) units, so 16 units per degree per
/// second. Accelerometer: 2 g over 8192 - (-8192) units, so 8192 units per g.
const CALIBRATION: [u8; 41] = [
	0x05, // Report ID
	0x00, 0x00, // gyro pitch bias
	0x00, 0x00, // gyro yaw bias
	0x00, 0x00, // gyro roll bias
	0x40, 0x1F, // gyro pitch plus (8000)
	0x40, 0x1F, // gyro yaw plus
	0x40, 0x1F, // gyro roll plus
	0xC0, 0xE0, // gyro pitch minus (-8000)
	0xC0, 0xE0, // gyro yaw minus
	0xC0, 0xE0, // gyro roll minus
	0xF4, 0x01, // gyro speed plus (500)
	0xF4, 0x01, // gyro speed minus (500)
	0x00, 0x20, // accel x plus (8192)
	0x00, 0xE0, // accel x minus (-8192)
	0x00, 0x20, // accel y plus
	0x00, 0xE0, // accel y minus
	0x00, 0x20, // accel z plus
	0x00, 0xE0, // accel z minus
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Feature report 0x02: the same calibration in the USB order (plus and minus for each axis).
/// SDL reads it over Bluetooth too, before report 0x05.
const USB_CALIBRATION: [u8; 37] = [
	0x02, // Report ID
	0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // gyro biases
	0x40, 0x1F, 0xC0, 0xE0, // gyro pitch plus, minus
	0x40, 0x1F, 0xC0, 0xE0, // gyro yaw plus, minus
	0x40, 0x1F, 0xC0, 0xE0, // gyro roll plus, minus
	0xF4, 0x01, 0xF4, 0x01, // gyro speed plus, minus
	0x00, 0x20, 0x00, 0xE0, // accel x plus, minus
	0x00, 0x20, 0x00, 0xE0, // accel y plus, minus
	0x00, 0x20, 0x00, 0xE0, // accel z plus, minus
	0x00, 0x00,
];

/// Feature report 0x12: pairing information. Bytes 1 to 6 hold the pad's address, reversed.
const PAIRING: [u8; 16] = [0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Feature report 0xA3: firmware information (build date, hardware and firmware versions).
const FIRMWARE: [u8; 49] = [
	0xA3, 0x41, 0x75, 0x67, 0x20, 0x20, 0x33, 0x20, 0x32, 0x30, 0x31, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x37,
	0x3A, 0x30, 0x31, 0x3A, 0x31, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x31, 0x03,
	0x00, 0x00, 0x00, 0x49, 0x00, 0x05, 0x00, 0x00, 0x80, 0x03, 0x00,
];

pub(super) struct DualShock4 {
	mac: [u8; 6],
	start: Instant,
}

impl DualShock4 {
	pub fn new(mac: [u8; 6]) -> Self {
		Self {
			mac,
			start: Instant::now(),
		}
	}
}

/// The status byte: battery level in tens of percent, with 0x10 when the cable is in (charging);
/// 11 with the cable means full.
fn battery_status(state: &PadState) -> u8 {
	let charge = (state.battery_percent / 10).min(10);
	match state.battery_state {
		BatteryState::Full => 0x1B,
		BatteryState::Charging => 0x10 | charge,
		BatteryState::Discharging => charge,
	}
}

impl Profile for DualShock4 {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_BLUETOOTH,
			vendor: 0x054C,
			product: 0x05C4,
			version: 0x0100,
			descriptor: DESCRIPTOR,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		// The sensor timestamp counts in units of 16/3 µs.
		let timestamp = ((self.start.elapsed().as_micros() * 3) / 16) as u16;

		let mut report = vec![0u8; INPUT_REPORT_SIZE];
		report[0] = INPUT_REPORT;
		// Full report (HID data present).
		report[1] = 0x80;
		let p = 3;
		report[p] = axis_u8(state.left_stick.0);
		report[p + 1] = axis_u8_inverted(state.left_stick.1);
		report[p + 2] = axis_u8(state.right_stick.0);
		report[p + 3] = axis_u8_inverted(state.right_stick.1);
		report[p + 4] = buttons0(state);
		report[p + 5] = buttons1(state);
		for (flag, bit) in [(buttons::HOME, 0x01), (buttons::TOUCHPAD, 0x02)] {
			if state.pressed(flag) {
				report[p + 6] |= bit;
			}
		}
		report[p + 7] = state.left_trigger;
		report[p + 8] = state.right_trigger;
		report[p + 9..p + 11].copy_from_slice(&timestamp.to_le_bytes());
		report[p + 11] = ((u32::from(state.battery_percent.min(100)) * 255 + 50) / 100) as u8;
		write_motion(&mut report, p + 12, state, GYRO_SCALE, ACCEL_SCALE);
		report[p + 29] = battery_status(state);
		// One touch report: a timestamp byte and two points.
		report[p + 32] = 1;
		report[p + 34..p + 38].copy_from_slice(&touch_point(&state.touch[0], TOUCHPAD_HEIGHT));
		report[p + 38..p + 42].copy_from_slice(&touch_point(&state.touch[1], TOUCHPAD_HEIGHT));
		crc::sign(crc::INPUT_SEED, &mut report);
		report
	}

	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		let report = match number {
			// Only Bluetooth reports carry a CRC.
			USB_CALIBRATION_REPORT => return Some(USB_CALIBRATION.to_vec()),
			CALIBRATION_REPORT => CALIBRATION.to_vec(),
			PAIRING_REPORT => {
				let mut report = PAIRING.to_vec();
				for (i, byte) in self.mac.iter().rev().enumerate() {
					report[1 + i] = *byte;
				}
				report
			},
			FIRMWARE_REPORT => FIRMWARE.to_vec(),
			_ => return None,
		};
		Some(signed_feature(report))
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		let offset = match report.first() {
			Some(&USB_OUTPUT_REPORT) if report.len() >= 32 => 1,
			Some(&BT_OUTPUT_REPORT) if report.len() >= 78 => {
				// A report that claims a CRC but has a wrong one is ignored (SDL sends one to
				// keep the connection alive).
				if report[1] & HW_CONTROL_CRC != 0 && !crc::check(crc::OUTPUT_SEED, report) {
					return;
				}
				3
			},
			_ => {
				tracing::trace!("Unhandled DualShock 4 output report: {report:02x?}");
				return;
			},
		};
		let common = &report[offset..];
		let (flag0, flag1) = (common[0], common[1]);
		if flag0 & FLAG0_RUMBLE != 0 {
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: u16::from(common[4]) * 257,
				high_frequency: u16::from(common[3]) * 257,
			});
		} else if flag0 == 0 && flag1 == 0 {
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: 0,
				high_frequency: 0,
			});
		}
		if flag0 & FLAG0_LIGHTBAR != 0 {
			reaction.feedback.push(Feedback::Led {
				red: common[5],
				green: common[6],
				blue: common[7],
			});
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(Duration::from_millis(10))
	}
}

#[cfg(test)]
mod tests {
	use super::super::TouchPoint;
	use super::*;

	const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x01, 0x00];

	#[test]
	fn report_layout() {
		let mut pad = DualShock4::new(MAC);
		let state = PadState {
			buttons: buttons::B | buttons::DOWN | buttons::RIGHT_SHOULDER | buttons::BACK | buttons::HOME,
			left_trigger: 0,
			right_trigger: 0xFF,
			left_stick: (0, 0),
			right_stick: (0, 32767),
			accel: [GRAVITY, 0.0, 0.0],
			gyro: [0.0, 0.0, -100.0],
			touch: [
				TouchPoint::default(),
				TouchPoint {
					id: 9,
					active: true,
					x: 0.0,
					y: 1.0,
				},
			],
			battery_state: BatteryState::Discharging,
			battery_percent: 30,
		};
		let report = pad.input_report(&state);
		assert_eq!(report.len(), 78);
		assert_eq!(&report[0..3], &[0x11, 0x80, 0x00]);
		assert_eq!(&report[3..12], &[0x80, 0x80, 0x80, 0x00, 0x44, 0x1A, 0x01, 0x00, 0xFF]);
		// Battery level byte, gyro z = -100 * 16 = -1600, accel x = 8192.
		assert_eq!(report[14], 77);
		assert_eq!(&report[15..27], &[0, 0, 0, 0, 0xC0, 0xF9, 0x00, 0x20, 0, 0, 0, 0]);
		assert_eq!(report[32], 0x03);
		assert_eq!(report[35], 1);
		assert_eq!(&report[37..41], &[0x80, 0, 0, 0]);
		// y = 941 = 0x3AD.
		assert_eq!(&report[41..45], &[0x09, 0x00, 0xD0, 0x3A]);
		assert!(crc::check(crc::INPUT_SEED, &report));
	}

	#[test]
	fn feature_reports() {
		let mut pad = DualShock4::new(MAC);
		let calibration = pad.feature_report(CALIBRATION_REPORT).unwrap();
		assert_eq!(
			&calibration[7..19],
			&[0x40, 0x1F, 0x40, 0x1F, 0x40, 0x1F, 0xC0, 0xE0, 0xC0, 0xE0, 0xC0, 0xE0]
		);
		assert!(crc::check(crc::FEATURE_SEED, &calibration));
		let usb_calibration = pad.feature_report(USB_CALIBRATION_REPORT).unwrap();
		assert_eq!(&usb_calibration[7..11], &[0x40, 0x1F, 0xC0, 0xE0]);
		assert_eq!(usb_calibration.len(), 37);
		let pairing = pad.feature_report(PAIRING_REPORT).unwrap();
		assert_eq!(&pairing[0..7], &[0x12, 0x00, 0x01, 0x33, 0x22, 0x11, 0x00]);
		assert_eq!(pad.feature_report(FIRMWARE_REPORT).unwrap().len(), 49);
		assert_eq!(pad.feature_report(0x81), None);
	}

	#[test]
	fn output_reports() {
		let mut pad = DualShock4::new(MAC);
		let mut report = vec![0u8; 78];
		report[0] = 0x11;
		report[1] = 0xC0;
		report[3] = FLAG0_RUMBLE | FLAG0_LIGHTBAR;
		report[6] = 0x10; // right (high frequency)
		report[7] = 0x20; // left (low frequency)
		report[8..11].copy_from_slice(&[1, 2, 3]);
		crc::sign(crc::OUTPUT_SEED, &mut report);
		let mut reaction = Reaction::default();
		pad.output_report(&report, &PadState::default(), &mut reaction);
		assert_eq!(
			reaction.feedback,
			vec![
				Feedback::Rumble {
					low_frequency: 0x2020,
					high_frequency: 0x1010
				},
				Feedback::Led {
					red: 1,
					green: 2,
					blue: 3
				},
			]
		);

		// A keep-alive report with a CRC flag but no CRC does nothing.
		let mut keep_alive = vec![0u8; 78];
		keep_alive[0] = 0x11;
		keep_alive[1] = 0xC0;
		let mut reaction = Reaction::default();
		pad.output_report(&keep_alive, &PadState::default(), &mut reaction);
		assert!(reaction.feedback.is_empty());

		// USB report 0x05 without flags stops the motors.
		let mut usb = vec![0u8; 32];
		usb[0] = 0x05;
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
}
