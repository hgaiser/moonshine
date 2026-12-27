//! The USB device of a wired DualSense, for the kernel's USB/IP driver.
//!
//! The driver sends each USB request as a message on a socket, and gets an answer for each (the
//! kernel's `Documentation/usb/usbip_protocol.rst`). The pad's sound card only has to exist, as the
//! games play to Moonshine's own card: the device refuses to switch its sound on.
//!
//! The answers to the control requests follow vds: see [`super::descriptors`].

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::descriptors as ds;
use super::{Feedback, Shared};

/// The device's number for the driver: bus 1, device 1.
pub(super) const DEVICE_ID: u32 = 1 << 16 | 1;
/// USB/IP's number for high speed.
pub(super) const SPEED: u32 = 3;

/// A real pad sends its state each 4 ms.
const REPORT_INTERVAL: Duration = Duration::from_millis(4);

const HEADER_SIZE: usize = 48;
const MAX_TRANSFER: u32 = 1 << 20;

const SUBMIT: u32 = 1;
const UNLINK: u32 = 2;
const SUBMIT_ANSWER: u32 = 3;
const UNLINK_ANSWER: u32 = 4;

/// A HID report's type, in the control requests.
const INPUT: u8 = 1;
const OUTPUT: u8 = 2;

/// The sound card's volume: 1/256 dB, from -100 dB to 0 dB in steps of 1 dB.
const VOLUME_MIN: i16 = -100 * 256;
const VOLUME_MAX: i16 = 0;
const VOLUME_STEP: i16 = 256;

/// Answers the driver on `socket` until it closes.
pub(super) fn serve<F: Fn(Feedback)>(mut socket: &UnixStream, pad: &Shared<F>) -> Result<()> {
	let mut device = Device {
		pad,
		volumes: [VOLUME_MAX; 2],
	};
	// The driver's requests for the pad's state: their number, and the size of their buffer.
	let mut waiting: VecDeque<(u32, usize)> = VecDeque::new();
	let mut next_report = Instant::now();
	loop {
		if let Some(&(number, size)) = waiting.front() {
			let left = next_report.saturating_duration_since(Instant::now());
			if left.is_zero() || !is_readable(socket, left)? {
				waiting.pop_front();
				let report = pad.input_report();
				let report = &report[..size.min(report.len())];
				answer(socket, number, 0, report.len(), report)?;
				next_report = (next_report + REPORT_INTERVAL).max(Instant::now());
				continue;
			}
		}

		let mut header = [0; HEADER_SIZE];
		socket.read_exact(&mut header)?;
		let field = |index: usize| u32::from_be_bytes(header[index * 4..][..4].try_into().expect("four bytes"));
		let number = field(1);
		if field(0) == UNLINK {
			let before = waiting.len();
			waiting.retain(|(waiting, _)| *waiting != field(5));
			let status = if waiting.len() < before { -libc::ECONNRESET } else { 0 };
			socket.write_all(&message(UNLINK_ANSWER, number, status, 0))?;
			continue;
		}
		let (is_in, endpoint, size) = (field(3) == 1, field(4), field(6));
		if field(0) != SUBMIT || size > MAX_TRANSFER {
			return Err(Error::new(ErrorKind::InvalidData, "unknown request"));
		}
		let mut data = vec![0; if is_in { 0 } else { size as usize }];
		socket.read_exact(&mut data)?;

		match endpoint {
			0 => {
				let setup = header[40..].try_into().expect("eight bytes");
				match device.control(setup, &data) {
					Some(reply) if is_in => {
						let reply = &reply[..reply.len().min(size as usize)];
						answer(socket, number, 0, reply.len(), reply)?;
					},
					Some(_) => answer(socket, number, 0, data.len(), &[])?,
					None => answer(socket, number, -libc::EPIPE, 0, &[])?,
				}
			},
			ds::HID_IN_ENDPOINT if is_in => waiting.push_back((number, size as usize)),
			ds::HID_OUT_ENDPOINT if !is_in => {
				pad.output_report(&data);
				answer(socket, number, 0, data.len(), &[])?;
			},
			_ => answer(socket, number, -libc::EPIPE, 0, &[])?,
		}
	}
}

fn is_readable(socket: &UnixStream, timeout: Duration) -> Result<bool> {
	let timeout = Timespec::try_from(timeout).map_err(Error::other)?;
	let mut sockets = [PollFd::new(socket, PollFlags::IN)];
	let ready = rustix::io::retry_on_intr(|| poll(&mut sockets, Some(&timeout)))?;
	Ok(ready > 0)
}

/// The header of an answer to the request `number`.
fn message(kind: u32, number: u32, status: i32, size: usize) -> [u8; HEADER_SIZE] {
	let mut header = [0; HEADER_SIZE];
	for (index, value) in [(0, kind), (1, number), (5, status as u32), (6, size as u32)] {
		header[index * 4..][..4].copy_from_slice(&value.to_be_bytes());
	}
	header
}

/// Answers the request `number`, of which the device moved `size` bytes. `data` is what the driver
/// gets with it.
fn answer(mut socket: &UnixStream, number: u32, status: i32, size: usize, data: &[u8]) -> Result<()> {
	let header = message(SUBMIT_ANSWER, number, status, size);
	socket.write_all(&[&header, data].concat())
}

struct Device<'a, F> {
	pad: &'a Shared<F>,
	/// Of the speaker and of the microphone. The kernel checks that they change.
	volumes: [i16; 2],
}

impl<F: Fn(Feedback)> Device<'_, F> {
	/// The answer to a control request, or `None` to refuse it.
	fn control(&mut self, setup: [u8; 8], data: &[u8]) -> Option<Vec<u8>> {
		// The two bytes of the value and of the index mean different things for each request.
		let [kind, request, number, class, interface, unit, ..] = setup;
		let is_hid = interface == ds::HID_INTERFACE;
		match (kind, request) {
			// Get descriptor, get status, and the settings, which change nothing here.
			(0x80 | 0x81, 0x06) => descriptor(class, number),
			(0x80..=0x82, 0x00) => Some(vec![0; 2]),
			// The first setting of an interface has no sound.
			(0x01, 0x0B) if number != 0 => None,
			(0x00..=0x02, _) => Some(Vec::new()),
			// Get report, set report, and set idle.
			(0xA1, 0x01) if is_hid => Some(self.report(class, number)),
			(0x21, 0x09) if is_hid => {
				if class == OUTPUT {
					self.pad.output_report(data);
				}
				Some(Vec::new())
			},
			(0x21, 0x0A) if is_hid => Some(Vec::new()),
			(0x21 | 0xA1, _) => self.sound_setting(request, class, unit, data),
			_ => None,
		}
	}

	fn report(&self, kind: u8, number: u8) -> Vec<u8> {
		if kind == INPUT {
			return self.pad.input_report().to_vec();
		}
		// An empty report for an unknown number, as vds does.
		self.pad.feature_report(number).unwrap_or_else(|| {
			let mut report = vec![0; 64];
			report[0] = number;
			report
		})
	}

	/// Mute (which does nothing) and the volume.
	fn sound_setting(&mut self, request: u8, setting: u8, unit: u8, data: &[u8]) -> Option<Vec<u8>> {
		const MUTE: u8 = 1;
		const VOLUME: u8 = 2;
		let index = ds::FEATURE_UNITS.iter().position(|known| *known == unit)?;
		let volume = &mut self.volumes[index];
		let value = match (setting, request) {
			(MUTE, 0x01) => return Some(Vec::new()),
			(MUTE, 0x81) => return Some(vec![0]),
			(VOLUME, 0x01) => {
				*volume = i16::from_le_bytes(data.try_into().ok()?);
				return Some(Vec::new());
			},
			(VOLUME, 0x81) => *volume,
			(VOLUME, 0x82) => VOLUME_MIN,
			(VOLUME, 0x83) => VOLUME_MAX,
			(VOLUME, 0x84) => VOLUME_STEP,
			_ => return None,
		};
		Some(value.to_le_bytes().to_vec())
	}
}

fn descriptor(kind: u8, index: u8) -> Option<Vec<u8>> {
	const STRING: u8 = 3;
	Some(match (kind, index) {
		(1, _) => ds::DEVICE.to_vec(),
		(2, _) => ds::CONFIGURATION.to_vec(),
		// The languages: US English.
		(STRING, 0) => vec![4, STRING, 0x09, 0x04],
		(STRING, _) => {
			let text = ds::STRINGS.get(usize::from(index) - 1)?;
			let mut string = vec![2 + 2 * text.len() as u8, STRING];
			string.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
			string
		},
		(0x22, _) => ds::HID_REPORT.to_vec(),
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use std::sync::mpsc;

	use super::super::tests::shared;
	use super::*;

	/// The driver's side of the socket.
	struct Driver(UnixStream);

	impl Driver {
		/// A device, and the feedback of its pad.
		fn new() -> (Self, mpsc::Receiver<Feedback>, std::thread::JoinHandle<Result<()>>) {
			let (driver, ours) = UnixStream::pair().unwrap();
			driver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
			let (pad, feedback) = shared();
			let thread = std::thread::spawn(move || serve(&ours, &pad));
			(Self(driver), feedback, thread)
		}

		/// Sends the request `number` for `size` bytes to or from `endpoint`.
		fn submit(&mut self, number: u32, endpoint: u32, is_in: bool, size: u32, setup: [u8; 8]) {
			let mut request = message(SUBMIT, number, 0, size as usize);
			request[12..16].copy_from_slice(&u32::from(is_in).to_be_bytes());
			request[16..20].copy_from_slice(&endpoint.to_be_bytes());
			request[40..].copy_from_slice(&setup);
			self.0.write_all(&request).unwrap();
		}

		/// An answer's kind, number, status and size, and the `rest` bytes after it.
		fn answer(&mut self, rest: usize) -> ([i32; 4], Vec<u8>) {
			let mut header = [0; HEADER_SIZE];
			self.0.read_exact(&mut header).unwrap();
			let mut bytes = vec![0; rest];
			self.0.read_exact(&mut bytes).unwrap();
			let field = |index: usize| i32::from_be_bytes(header[index * 4..][..4].try_into().unwrap());
			([0, 1, 5, 6].map(field), bytes)
		}
	}

	#[test]
	fn answers_control_requests() {
		let (mut driver, _feedback, _) = Driver::new();
		// The kernel first asks for the start of the configuration.
		driver.submit(1, 0, true, 9, [0x80, 6, 0, 2, 0, 0, 9, 0]);
		let (header, configuration) = driver.answer(9);
		assert_eq!(header, [3, 1, 0, 9]);
		assert_eq!(configuration, ds::CONFIGURATION[..9]);
		// An unknown descriptor, and the speaker's sound.
		for (number, is_in, setup) in [
			(2, true, [0x80, 6, 0, 9, 0, 0, 0, 0]),
			(3, false, [1, 0x0B, 1, 0, 1, 0, 0, 0]),
		] {
			driver.submit(number, 0, is_in, 0, setup);
			assert_eq!(driver.answer(0).0, [3, number as i32, -libc::EPIPE, 0]);
		}
	}

	#[test]
	fn sends_the_state_and_takes_the_feedback() {
		let (mut driver, feedback, _) = Driver::new();
		let start = Instant::now();
		for number in 1..=5 {
			driver.submit(number, ds::HID_IN_ENDPOINT, true, 64, [0; 8]);
			let (header, report) = driver.answer(64);
			assert_eq!((header, report[0]), ([3, number as i32, 0, 64], 0x01));
		}
		// The device can be up to one report ahead of `start`.
		assert!(start.elapsed() >= 3 * REPORT_INTERVAL);

		driver.submit(6, ds::HID_OUT_ENDPOINT, false, 48, [0; 8]);
		let mut output = [0; 48];
		(output[0], output[1], output[3]) = (0x02, 0x01, 0xFF);
		driver.0.write_all(&output).unwrap();
		assert_eq!(driver.answer(0).0, [3, 6, 0, 48]);
		assert!(matches!(feedback.recv().unwrap(), Feedback::Rumble { .. }));
	}

	#[test]
	fn a_request_can_be_cancelled() {
		let (mut driver, _feedback, _) = Driver::new();
		// The device needs 4 ms for each, so it does not get to the last one.
		const LAST: u32 = 100;
		for number in 1..=LAST {
			driver.submit(number, ds::HID_IN_ENDPOINT, true, 64, [0; 8]);
		}
		for (number, status) in [(LAST + 1, -libc::ECONNRESET), (LAST + 2, 0)] {
			// The number to cancel is where an answer has its status.
			driver.0.write_all(&message(UNLINK, number, LAST as i32, 0)).unwrap();
			let answer = loop {
				let (header, _) = driver.answer(0);
				if header[0] == UNLINK_ANSWER as i32 {
					break header;
				}
				driver.0.read_exact(&mut [0; 64]).unwrap();
			};
			assert_eq!(answer, [4, number as i32, status, 0]);
		}
	}

	#[test]
	fn ends_with_the_driver() {
		let (driver, _feedback, device) = Driver::new();
		drop(driver);
		assert!(device.join().unwrap().is_err());
	}

	#[test]
	fn the_descriptors_agree() {
		let configuration = ds::CONFIGURATION;
		assert_eq!(usize::from(configuration[2]), configuration.len());
		let hid = configuration.windows(2).position(|bytes| bytes == [9, 0x21]).unwrap();
		let size = u16::from_le_bytes([configuration[hid + 7], configuration[hid + 8]]);
		assert_eq!(usize::from(size), ds::HID_REPORT.len());
		let product = descriptor(3, 2).unwrap();
		assert_eq!((product.len(), usize::from(product[0])), (60, 60));
		assert_eq!(descriptor(3, 3), None);
	}

	#[test]
	fn keeps_the_volume() {
		let (pad, _feedback) = shared();
		let mut device = Device {
			pad: &pad,
			volumes: [VOLUME_MAX; 2],
		};
		let quiet = VOLUME_STEP * -20;
		let set = [0x21, 0x01, 0, 2, 0, 5, 2, 0];
		assert_eq!(device.control(set, &quiet.to_le_bytes()), Some(Vec::new()));
		let mut volume = |unit| device.control([0xA1, 0x81, 0, 2, 0, unit, 2, 0], &[]).unwrap();
		assert_eq!(volume(5), quiet.to_le_bytes());
		assert_eq!(volume(2), VOLUME_MAX.to_le_bytes());
	}
}
