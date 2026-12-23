// SPDX-License-Identifier: MIT
// USB device model of a DualSense: standard, HID and UAC1 control requests,
// interface state, input reports. Independent of the transport (USB/IP here).
// Rust port of the C++ port of module/vds_usb_core.c from vds, Copyright (C)
// 2026 Jihong Min, MIT License.
// Differences: the reports come from the program (`Hid`) instead of a real
// controller, and the volume starts at 0 dB.

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::descriptors as ds;

// Standard requests (USB 2.0, chapter 9).
const REQ_GET_STATUS: u8 = 0x00;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_SET_FEATURE: u8 = 0x03;
const REQ_SET_ADDRESS: u8 = 0x05;
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_GET_CONFIGURATION: u8 = 0x08;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_GET_INTERFACE: u8 = 0x0a;
const REQ_SET_INTERFACE: u8 = 0x0b;

const DT_DEVICE: u8 = 0x01;
const DT_CONFIG: u8 = 0x02;
const DT_STRING: u8 = 0x03;
const DT_DEVICE_QUALIFIER: u8 = 0x06;
const DT_HID: u8 = 0x21;
const DT_HID_REPORT: u8 = 0x22;

const DIR_IN: u8 = 0x80;
const TYPE_MASK: u8 = 0x60;
const TYPE_STANDARD: u8 = 0x00;
const TYPE_CLASS: u8 = 0x20;
const RECIP_MASK: u8 = 0x1f;
const RECIP_INTERFACE: u8 = 0x01;

// HID class requests.
const HID_REQ_GET_REPORT: u8 = 0x01;
const HID_REQ_GET_IDLE: u8 = 0x02;
const HID_REQ_GET_PROTOCOL: u8 = 0x03;
const HID_REQ_SET_REPORT: u8 = 0x09;
const HID_REQ_SET_IDLE: u8 = 0x0a;
const HID_REQ_SET_PROTOCOL: u8 = 0x0b;
const HID_REPORT_INPUT: u8 = 0x01;
const HID_REPORT_OUTPUT: u8 = 0x02;
const HID_REPORT_FEATURE: u8 = 0x03;

// UAC1 class requests (Feature Unit).
const UAC_SET_CUR: u8 = 0x01;
const UAC_GET_CUR: u8 = 0x81;
const UAC_GET_MIN: u8 = 0x82;
const UAC_GET_MAX: u8 = 0x83;
const UAC_GET_RES: u8 = 0x84;
const UAC_FU_MUTE: u8 = 0x01;
const UAC_FU_VOLUME: u8 = 0x02;

// UAC1 volume: signed 8.8 dB, from -100 dB to 0 dB in 1 dB steps.
const VOLUME_MIN: i16 = -100 * 256;
const VOLUME_MAX: i16 = 0;
const VOLUME_RES: i16 = 0x0100;

const LANGIDS: [u8; 4] = [0x04, DT_STRING, 0x09, 0x04];
const STATUS_ZERO: [u8; 2] = [0, 0];

/// Parsed 8-byte USB SETUP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupPacket {
	pub request_type: u8,
	pub request: u8,
	pub value: u16,
	pub index: u16,
	pub length: u16,
}

impl SetupPacket {
	/// Parses the 8 raw SETUP bytes (little-endian fields, USB format).
	pub fn parse(raw: &[u8; 8]) -> Self {
		Self {
			request_type: raw[0],
			request: raw[1],
			value: u16::from_le_bytes([raw[2], raw[3]]),
			index: u16::from_le_bytes([raw[4], raw[5]]),
			length: u16::from_le_bytes([raw[6], raw[7]]),
		}
	}
}

/// Outcome of a control request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlResult {
	/// 0, or -errno (`-libc::EPIPE` = STALL).
	pub status: i32,
	/// Reply of an IN request.
	pub data: Vec<u8>,
}

/// A 64-byte input report, report number (0x01) first.
pub type Report = [u8; ds::HID_REPORT_SIZE];

/// The pad behind the device's HID interface. The session's threads call it.
pub trait Hid: Send + Sync {
	/// The input report (0x01) for now. The kernel gets one each 4 ms.
	fn input_report(&self) -> Report;

	/// A feature report, or `None` if the pad has no such report.
	fn feature_report(&self, number: u8) -> Option<Vec<u8>>;

	/// Takes an output report (0x02: motors, triggers, lights and sound settings).
	fn output_report(&self, report: &[u8]);
}

/// What the control requests set.
#[derive(Debug)]
struct State {
	configuration: u8,
	audio_out_alt: u8,
	audio_in_alt: u8,
	hid_idle: u8,
	hid_protocol: u8,
	audio_mute: [u8; 2],
	audio_volume: [i16; 2],
}

/// Emulated DualSense: answers control requests and holds the input report
/// state. Thread-safe: the calls of a session (reader thread) and of its timer
/// thread may run concurrently.
pub struct DualSenseDevice {
	hid: Box<dyn Hid>,
	state: Mutex<State>,
}

fn low(v: u16) -> u8 {
	(v & 0xff) as u8
}

fn high(v: u16) -> u8 {
	(v >> 8) as u8
}

fn ok() -> ControlResult {
	ControlResult::default()
}

fn stall() -> ControlResult {
	ControlResult {
		status: -libc::EPIPE,
		data: Vec::new(),
	}
}

/// Reply of an IN request: at most `w_length` bytes of `data`.
fn reply(data: &[u8], w_length: u16) -> ControlResult {
	let n = data.len().min(usize::from(w_length));
	ControlResult {
		status: 0,
		data: data[..n].to_vec(),
	}
}

fn reply_u8(v: u8, w_length: u16) -> ControlResult {
	reply(&[v], w_length)
}

fn reply_le16(v: i16, w_length: u16) -> ControlResult {
	reply(&v.to_le_bytes(), w_length)
}

fn string_descriptor(s: &str, w_length: u16) -> ControlResult {
	let mut d = vec![0, DT_STRING];
	for c in s.bytes() {
		if d.len() + 2 > 255 {
			break;
		}
		d.push(c);
		d.push(0);
	}
	d[0] = d.len() as u8;
	reply(&d, w_length)
}

fn audio_feature_index(entity: u8) -> Option<usize> {
	match entity {
		ds::SPEAKER_FEATURE_UNIT => Some(0),
		ds::MIC_FEATURE_UNIT => Some(1),
		_ => None,
	}
}

impl DualSenseDevice {
	pub fn new(hid: Box<dyn Hid>) -> Self {
		Self {
			hid,
			state: Mutex::new(State {
				configuration: 0,
				audio_out_alt: 0,
				audio_in_alt: 0,
				hid_idle: 0,
				hid_protocol: 1,
				audio_mute: [0; 2],
				audio_volume: [VOLUME_MAX; 2],
			}),
		}
	}

	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Handles one control request; `out_data` is the OUT payload, if any.
	pub fn control(&self, setup: &SetupPacket, out_data: &[u8]) -> ControlResult {
		let ty = setup.request_type & TYPE_MASK;
		if ty == TYPE_STANDARD {
			return self.standard_request(setup);
		}
		if ty == TYPE_CLASS && (setup.request_type & RECIP_MASK) == RECIP_INTERFACE {
			if low(setup.index) == ds::HID_INTERFACE {
				return self.hid_request(setup, out_data);
			}
			return self.audio_request(setup, out_data);
		}
		stall()
	}

	/// Handles a report received on the interrupt OUT endpoint.
	pub fn interrupt_out(&self, report: &[u8]) {
		if !report.is_empty() {
			self.hid.output_report(report);
		}
	}

	/// The input report for one HID IN tick.
	pub fn input_report(&self) -> Report {
		self.hid.input_report()
	}

	fn standard_request(&self, setup: &SetupPacket) -> ControlResult {
		let desc_type = high(setup.value);
		let desc_index = low(setup.value);
		let intf = low(setup.index);
		let value = low(setup.value);
		let w_length = setup.length;

		match setup.request {
			REQ_GET_DESCRIPTOR => match desc_type {
				DT_DEVICE => reply(&ds::DEVICE_DESCRIPTOR, w_length),
				DT_CONFIG => reply(&ds::CONFIGURATION_DESCRIPTOR, w_length),
				DT_DEVICE_QUALIFIER => reply(&ds::DEVICE_QUALIFIER_DESCRIPTOR, w_length),
				DT_STRING => match desc_index {
					0 => reply(&LANGIDS, w_length),
					1 => string_descriptor(ds::MANUFACTURER, w_length),
					2 => string_descriptor(ds::PRODUCT, w_length),
					_ => stall(),
				},
				DT_HID_REPORT => {
					if intf != ds::HID_INTERFACE {
						return stall();
					}
					reply(&ds::HID_REPORT_DESCRIPTOR, w_length)
				},
				DT_HID => {
					if intf != ds::HID_INTERFACE {
						return stall();
					}
					reply(&ds::HID_DESCRIPTOR, w_length)
				},
				_ => stall(),
			},

			REQ_SET_ADDRESS => ok(),

			REQ_SET_CONFIGURATION => {
				if value != 0 && value != ds::CONFIGURATION_VALUE {
					return stall();
				}
				let mut s = self.lock();
				s.configuration = value;
				s.audio_out_alt = 0;
				s.audio_in_alt = 0;
				ok()
			},

			REQ_GET_CONFIGURATION => reply_u8(self.lock().configuration, w_length),

			REQ_SET_INTERFACE => {
				let alt = low(setup.value);
				if intf == ds::HID_INTERFACE || intf == ds::AUDIO_CONTROL_INTERFACE {
					return if alt != 0 { stall() } else { ok() };
				}
				if alt > 1 || (intf != ds::AUDIO_OUT_INTERFACE && intf != ds::AUDIO_IN_INTERFACE) {
					return stall();
				}
				let mut s = self.lock();
				if intf == ds::AUDIO_OUT_INTERFACE {
					s.audio_out_alt = alt;
				} else {
					s.audio_in_alt = alt;
				}
				ok()
			},

			REQ_GET_INTERFACE => {
				let s = self.lock();
				match intf {
					ds::AUDIO_OUT_INTERFACE => reply_u8(s.audio_out_alt, w_length),
					ds::AUDIO_IN_INTERFACE => reply_u8(s.audio_in_alt, w_length),
					ds::HID_INTERFACE | ds::AUDIO_CONTROL_INTERFACE => reply_u8(0, w_length),
					_ => stall(),
				}
			},

			REQ_GET_STATUS => reply(&STATUS_ZERO, w_length),

			REQ_CLEAR_FEATURE | REQ_SET_FEATURE => ok(),

			_ => stall(),
		}
	}

	fn hid_request(&self, setup: &SetupPacket, out_data: &[u8]) -> ControlResult {
		let report_type = high(setup.value);
		let report_id = low(setup.value);
		let w_length = setup.length;

		match setup.request {
			HID_REQ_GET_REPORT => {
				if report_type == HID_REPORT_FEATURE {
					// Unknown report: a zero report rather than a STALL, as vds does.
					let report = self.hid.feature_report(report_id).unwrap_or_else(|| {
						let mut zero = vec![0u8; usize::from(w_length.max(1))];
						zero[0] = report_id;
						zero
					});
					return reply(&report, w_length);
				}
				if report_type == HID_REPORT_INPUT && report_id == ds::INPUT_REPORT_ID {
					return reply(&self.input_report(), w_length);
				}
				let mut zero = vec![0u8; ds::HID_REPORT_SIZE];
				zero[0] = report_id;
				reply(&zero, w_length)
			},

			HID_REQ_SET_REPORT => {
				if report_type == HID_REPORT_OUTPUT {
					self.interrupt_out(out_data);
					return ok();
				}
				if report_type != HID_REPORT_FEATURE {
					return stall();
				}
				if out_data.len() > ds::HID_REPORT_SIZE {
					return stall();
				}
				ok()
			},

			HID_REQ_GET_IDLE => reply_u8(self.lock().hid_idle, w_length),

			HID_REQ_GET_PROTOCOL => reply_u8(self.lock().hid_protocol, w_length),

			HID_REQ_SET_IDLE => {
				self.lock().hid_idle = high(setup.value);
				ok()
			},

			HID_REQ_SET_PROTOCOL => {
				self.lock().hid_protocol = low(setup.value);
				ok()
			},

			_ => stall(),
		}
	}

	fn audio_request(&self, setup: &SetupPacket, out_data: &[u8]) -> ControlResult {
		let entity = high(setup.index);
		let intf = low(setup.index);
		let selector = high(setup.value);
		let w_length = setup.length;

		if intf != ds::AUDIO_CONTROL_INTERFACE {
			return stall();
		}
		let Some(fi) = audio_feature_index(entity) else {
			return stall();
		};

		if (setup.request_type & DIR_IN) != 0 {
			let s = self.lock();
			return match selector {
				UAC_FU_MUTE => {
					if setup.request != UAC_GET_CUR {
						return stall();
					}
					reply_u8(s.audio_mute[fi], w_length)
				},
				UAC_FU_VOLUME => match setup.request {
					UAC_GET_CUR => reply_le16(s.audio_volume[fi], w_length),
					UAC_GET_MIN => reply_le16(VOLUME_MIN, w_length),
					UAC_GET_MAX => reply_le16(VOLUME_MAX, w_length),
					UAC_GET_RES => reply_le16(VOLUME_RES, w_length),
					_ => stall(),
				},
				_ => stall(),
			};
		}

		if setup.request != UAC_SET_CUR {
			return stall();
		}
		let mut s = self.lock();
		if selector == UAC_FU_MUTE && !out_data.is_empty() {
			s.audio_mute[fi] = out_data[0];
			return ok();
		}
		if selector == UAC_FU_VOLUME && out_data.len() >= 2 {
			s.audio_volume[fi] = i16::from_le_bytes([out_data[0], out_data[1]]);
			return ok();
		}
		stall()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	/// A pad with one feature report, which keeps the output reports.
	#[derive(Clone, Default)]
	struct Pad(Arc<Mutex<Vec<Vec<u8>>>>);

	impl Hid for Pad {
		fn input_report(&self) -> Report {
			let mut report = [0; ds::HID_REPORT_SIZE];
			(report[0], report[20]) = (ds::INPUT_REPORT_ID, 0xab);
			report
		}

		fn feature_report(&self, number: u8) -> Option<Vec<u8>> {
			(number == 0x09).then(|| vec![0x09, 0xde, 0xad])
		}

		fn output_report(&self, report: &[u8]) {
			self.0.lock().unwrap().push(report.to_vec());
		}
	}

	fn device() -> DualSenseDevice {
		DualSenseDevice::new(Box::new(Pad::default()))
	}

	fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> SetupPacket {
		SetupPacket {
			request_type,
			request,
			value,
			index,
			length,
		}
	}

	#[test]
	fn setup_packet_parse_little_endian() {
		let raw = [0x80, 0x06, 0x00, 0x01, 0x09, 0x04, 0x12, 0x00];
		assert_eq!(
			SetupPacket::parse(&raw),
			SetupPacket {
				request_type: 0x80,
				request: 0x06,
				value: 0x0100,
				index: 0x0409,
				length: 0x0012,
			}
		);
		let raw = [0x21, 0x09, 0x34, 0x12, 0x03, 0x00, 0xff, 0x01];
		let s = SetupPacket::parse(&raw);
		assert_eq!((s.value, s.index, s.length), (0x1234, 3, 0x01ff));
	}

	#[test]
	fn get_descriptor_device_and_truncation() {
		let dev = device();
		let r = dev.control(&setup(0x80, 0x06, 0x0100, 0, 0xff), &[]);
		assert_eq!(r.status, 0);
		assert_eq!(r.data.len(), ds::DEVICE_DESCRIPTOR.len());
		assert_eq!(r.data, ds::DEVICE_DESCRIPTOR);

		let r = dev.control(&setup(0x80, 0x06, 0x0100, 0, 8), &[]);
		assert_eq!(r.data, &ds::DEVICE_DESCRIPTOR[..8]);
	}

	#[test]
	fn get_descriptor_configuration_and_qualifier() {
		let dev = device();
		let r = dev.control(&setup(0x80, 0x06, 0x0200, 0, 0xffff), &[]);
		assert_eq!(r.status, 0);
		assert_eq!(r.data.len(), 227);
		assert_eq!(r.data, ds::CONFIGURATION_DESCRIPTOR);

		let r = dev.control(&setup(0x80, 0x06, 0x0600, 0, 0xffff), &[]);
		assert_eq!(r.data, ds::DEVICE_QUALIFIER_DESCRIPTOR);
	}

	#[test]
	fn get_descriptor_hid_report_and_hid() {
		let dev = device();
		let r = dev.control(&setup(0x81, 0x06, 0x2200, 3, 0xffff), &[]);
		assert_eq!(r.status, 0);
		assert_eq!(r.data.len(), 289);
		assert_eq!(r.data, ds::HID_REPORT_DESCRIPTOR);

		let r = dev.control(&setup(0x81, 0x06, 0x2100, 3, 0xffff), &[]);
		assert_eq!(r.data, ds::HID_DESCRIPTOR);

		// The HID and report descriptors belong to interface 3 only.
		assert_eq!(
			dev.control(&setup(0x81, 0x06, 0x2200, 0, 0xffff), &[]).status,
			-libc::EPIPE
		);
		assert_eq!(
			dev.control(&setup(0x81, 0x06, 0x2100, 0, 0xffff), &[]).status,
			-libc::EPIPE
		);
	}

	#[test]
	fn get_descriptor_strings() {
		let dev = device();
		let r = dev.control(&setup(0x80, 0x06, 0x0300, 0, 0xff), &[]);
		assert_eq!(r.data, [0x04, 0x03, 0x09, 0x04]);

		let r = dev.control(&setup(0x80, 0x06, 0x0301, 0x0409, 0xff), &[]);
		assert_eq!(r.data[0] as usize, r.data.len());
		assert_eq!(r.data[1], 0x03);
		assert_eq!(r.data[2], b'S');
	}

	#[test]
	fn audio_volume_and_mute_requests() {
		let dev = device();
		// Speaker feature unit (entity 2), volume selector.
		let r = dev.control(&setup(0xa1, 0x81, 0x0200, 0x0200, 2), &[]);
		assert_eq!(r.data, [0x00, 0x00]);
		let r = dev.control(&setup(0xa1, 0x82, 0x0200, 0x0200, 2), &[]);
		assert_eq!(r.data, VOLUME_MIN.to_le_bytes());
		let r = dev.control(&setup(0xa1, 0x84, 0x0200, 0x0200, 2), &[]);
		assert_eq!(r.data, [0x00, 0x01]);

		assert_eq!(
			dev.control(&setup(0x21, 0x01, 0x0200, 0x0200, 2), &[0x00, 0xff]).status,
			0
		);
		let r = dev.control(&setup(0xa1, 0x81, 0x0200, 0x0200, 2), &[]);
		assert_eq!(r.data, [0x00, 0xff]);

		// Mute on the microphone feature unit (entity 5).
		dev.control(&setup(0x21, 0x01, 0x0100, 0x0500, 1), &[1]);
		let r = dev.control(&setup(0xa1, 0x81, 0x0100, 0x0500, 1), &[]);
		assert_eq!(r.data, [1]);
		// Unknown entity stalls.
		assert_eq!(
			dev.control(&setup(0xa1, 0x81, 0x0100, 0x0700, 1), &[]).status,
			-libc::EPIPE
		);
	}

	#[test]
	fn unknown_requests_stall_with_epipe() {
		let dev = device();
		// Vendor request type.
		assert_eq!(dev.control(&setup(0x40, 0x01, 0, 0, 0), &[]).status, -libc::EPIPE);
		// Unknown standard request.
		assert_eq!(dev.control(&setup(0x80, 0x55, 0, 0, 0), &[]).status, -libc::EPIPE);
		// Unknown HID class request.
		assert_eq!(dev.control(&setup(0xa1, 0x77, 0, 3, 0), &[]).status, -libc::EPIPE);
		// Unknown descriptor type.
		assert_eq!(dev.control(&setup(0x80, 0x06, 0x0500, 0, 8), &[]).status, -libc::EPIPE);
		// Unknown string index.
		assert_eq!(
			dev.control(&setup(0x80, 0x06, 0x0307, 0x0409, 8), &[]).status,
			-libc::EPIPE
		);
	}

	#[test]
	fn set_configuration() {
		let dev = device();
		let configuration = || dev.control(&setup(0x80, 0x08, 0, 0, 1), &[]).data;
		assert_eq!(configuration(), [0]);
		assert_eq!(dev.control(&setup(0x00, 0x09, 1, 0, 0), &[]).status, 0);
		assert_eq!(configuration(), [1]);
		assert_eq!(dev.control(&setup(0x00, 0x09, 2, 0, 0), &[]).status, -libc::EPIPE);
		assert_eq!(configuration(), [1]);
	}

	#[test]
	fn set_interface() {
		let dev = device();
		let alt = |interface| dev.control(&setup(0x81, 0x0a, 0, interface, 1), &[]).data;
		assert_eq!((alt(1), alt(2)), (vec![0], vec![0]));
		assert_eq!(dev.control(&setup(0x01, 0x0b, 1, 1, 0), &[]).status, 0);
		assert_eq!((alt(1), alt(2)), (vec![1], vec![0]));
		assert_eq!(dev.control(&setup(0x01, 0x0b, 2, 1, 0), &[]).status, -libc::EPIPE);
		// The HID and audio control interfaces have one setting.
		assert_eq!(dev.control(&setup(0x01, 0x0b, 0, 3, 0), &[]).status, 0);
		assert_eq!(dev.control(&setup(0x01, 0x0b, 1, 3, 0), &[]).status, -libc::EPIPE);
		assert_eq!(dev.control(&setup(0x01, 0x0b, 1, 0, 0), &[]).status, -libc::EPIPE);
	}

	#[test]
	fn get_report() {
		let dev = device();
		let get = |value, length| dev.control(&setup(0xa1, 0x01, value, 3, length), &[]).data;
		assert_eq!(get(0x0309, 64), [0x09, 0xde, 0xad]);
		assert_eq!(get(0x0309, 2), [0x09, 0xde]);
		// The pad has no such report: a zero report that starts with the number.
		assert_eq!(get(0x0377, 4), [0x77, 0, 0, 0]);
		let input = get(0x0101, 64);
		assert_eq!((input.len(), input[0], input[20]), (64, 0x01, 0xab));
	}

	#[test]
	fn set_report() {
		let pad = Pad::default();
		let dev = DualSenseDevice::new(Box::new(pad.clone()));
		assert_eq!(dev.control(&setup(0x21, 0x09, 0x0202, 3, 4), &[2, 1, 2, 3]).status, 0);
		dev.interrupt_out(&[2, 9, 9]);
		dev.interrupt_out(&[]);
		// A feature report is accepted, and has no effect.
		assert_eq!(dev.control(&setup(0x21, 0x09, 0x0305, 3, 2), &[5, 0x42]).status, 0);
		assert_eq!(*pad.0.lock().unwrap(), [vec![2, 1, 2, 3], vec![2, 9, 9]]);

		let too_long = dev.control(&setup(0x21, 0x09, 0x0305, 3, 65), &[0; 65]);
		assert_eq!(too_long.status, -libc::EPIPE);
		let input = dev.control(&setup(0x21, 0x09, 0x0105, 3, 2), &[5, 1]);
		assert_eq!(input.status, -libc::EPIPE);
	}
}
