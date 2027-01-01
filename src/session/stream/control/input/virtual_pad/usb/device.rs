//! The USB device of a wired pad, for the kernel's USB/IP driver.
//!
//! The driver sends each USB request as a message on a socket, and gets an answer for each (the
//! kernel's `Documentation/usb/usbip_protocol.rst`). A DualSense's sound card only has to exist, as
//! the games play to Moonshine's own card: the device refuses to switch its sound on.
//!
//! The answers to the control requests follow vds: see [`super::descriptors`].

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};

use super::descriptors::{Descriptors, FEATURE_UNITS};
use super::{Feedback, Shared};

/// The device's number for the driver: bus 1, device 1.
pub(super) const DEVICE_ID: u32 = 1 << 16 | 1;

const HEADER_SIZE: usize = 48;
const MAX_TRANSFER: u32 = 1 << 20;

const SUBMIT: u32 = 1;
const UNLINK: u32 = 2;
const SUBMIT_ANSWER: u32 = 3;
const UNLINK_ANSWER: u32 = 4;

/// The type of an input report, in the control requests.
const INPUT: u8 = 1;

/// The sound card's volume: 1/256 dB, from -100 dB to 0 dB in steps of 1 dB.
const VOLUME_MIN: i16 = -100 * 256;
const VOLUME_MAX: i16 = 0;
const VOLUME_STEP: i16 = 256;

/// The most reports that wait for the driver, which takes each one at once.
const OUTBOX_SIZE: usize = 64;

/// The reports that the driver gets next: a state for each change, and answers to commands.
pub(super) struct Outbox {
	reports: Mutex<Reports>,
	/// Wakes the pad's thread.
	event: OwnedFd,
}

#[derive(Default)]
struct Reports {
	queue: VecDeque<Vec<u8>>,
	/// Whether a program has the pad open. Nobody wants the changes from before that.
	open: bool,
}

impl Outbox {
	pub fn new() -> Result<Self> {
		Ok(Self {
			reports: Mutex::default(),
			event: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
		})
	}

	fn lock(&self) -> MutexGuard<'_, Reports> {
		self.reports.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Sends a changed state, if a program has the pad open.
	pub fn change(&self, state: Vec<u8>) {
		let reports = &mut *self.lock();
		if reports.open {
			self.push(reports, state);
		}
	}

	/// Sends the answer to a command.
	pub fn reply(&self, report: Vec<u8>) {
		self.push(&mut self.lock(), report);
	}

	fn push(&self, reports: &mut Reports, report: Vec<u8>) {
		if reports.queue.len() == OUTBOX_SIZE {
			reports.queue.pop_front();
		}
		reports.queue.push_back(report);
		let _ = rustix::io::write(&self.event, &1u64.to_ne_bytes());
	}

	fn pop(&self) -> Option<Vec<u8>> {
		let reports = &mut *self.lock();
		let report = reports.queue.pop_front();
		if reports.queue.is_empty() {
			let _ = rustix::io::read(&self.event, &mut [0; 8]);
		}
		report
	}

	fn set_open(&self, open: bool) {
		let reports = &mut *self.lock();
		reports.open = open;
		if !open {
			reports.queue.clear();
		}
	}
}

/// Answers the driver on `socket` until it closes. The pad sends each change right away, and its state
/// each `interval` when nothing changes.
pub(super) fn serve<F: Fn(Feedback)>(
	mut socket: &UnixStream,
	pad: &Shared<F>,
	descriptors: &Descriptors,
	interval: Duration,
) -> Result<()> {
	let mut device = Device {
		pad,
		descriptors,
		volumes: [VOLUME_MAX; 2],
	};
	// The driver's requests for the pad's state: their number, and the size of their buffer.
	let mut waiting: VecDeque<(u32, usize)> = VecDeque::new();
	let mut next_report = Instant::now();
	loop {
		if let Some(&(number, size)) = waiting.front() {
			let left = next_report.saturating_duration_since(Instant::now());
			let report = match pad.outbox.pop() {
				Some(report) => Some(report),
				None if left.is_zero() => Some(pad.input_report()),
				None => match wait(socket, &pad.outbox, left)? {
					Event::Request => None,
					Event::Change => continue,
					Event::Timeout => Some(pad.input_report()),
				},
			};
			if let Some(report) = report {
				waiting.pop_front();
				let report = &report[..size.min(report.len())];
				answer(socket, number, 0, report.len(), report)?;
				next_report = Instant::now() + interval;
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
			// The driver cancels its last request when the last program closes the pad.
			if waiting.is_empty() {
				pad.outbox.set_open(false);
			}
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
			_ if is_in && endpoint == descriptors.hid_in => {
				pad.outbox.set_open(true);
				waiting.push_back((number, size as usize));
			},
			_ if !is_in && endpoint == descriptors.hid_out => {
				pad.output_report(&data);
				answer(socket, number, 0, data.len(), &[])?;
			},
			_ => answer(socket, number, -libc::EPIPE, 0, &[])?,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	Request,
	Change,
	Timeout,
}

fn wait(socket: &UnixStream, outbox: &Outbox, timeout: Duration) -> Result<Event> {
	let timeout = Timespec::try_from(timeout).map_err(Error::other)?;
	let mut fds = [
		PollFd::new(socket, PollFlags::IN),
		PollFd::new(&outbox.event, PollFlags::IN),
	];
	rustix::io::retry_on_intr(|| poll(&mut fds, Some(&timeout)))?;
	Ok(if !fds[0].revents().is_empty() {
		Event::Request
	} else if !fds[1].revents().is_empty() {
		Event::Change
	} else {
		Event::Timeout
	})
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
	descriptors: &'a Descriptors,
	/// Of the speaker and of the microphone. The kernel checks that they change.
	volumes: [i16; 2],
}

impl<F: Fn(Feedback)> Device<'_, F> {
	/// The answer to a control request, or `None` to refuse it.
	fn control(&mut self, setup: [u8; 8], data: &[u8]) -> Option<Vec<u8>> {
		// The two bytes of the value and of the index mean different things for each request.
		let [kind, request, number, class, interface, unit, ..] = setup;
		let is_hid = interface == self.descriptors.hid_interface;
		match (kind, request) {
			// Get descriptor, get status, and the settings, which change nothing here.
			(0x80 | 0x81, 0x06) => self.descriptor(class, number),
			(0x80..=0x82, 0x00) => Some(vec![0; 2]),
			// The first setting of an interface has no sound.
			(0x01, 0x0B) if number != 0 => None,
			(0x00..=0x02, _) => Some(Vec::new()),
			// Get report, set report, and set idle.
			(0xA1, 0x01) if is_hid => self.report(class, number),
			(0x21, 0x09) if is_hid => {
				self.pad.output_report(data);
				Some(Vec::new())
			},
			(0x21, 0x0A) if is_hid => Some(Vec::new()),
			(0x21 | 0xA1, _) => self.sound_setting(request, class, unit, data),
			_ => None,
		}
	}

	fn report(&self, kind: u8, number: u8) -> Option<Vec<u8>> {
		if kind == INPUT {
			return Some(self.pad.input_report());
		}
		self.pad.feature_report(number)
	}

	fn descriptor(&self, kind: u8, index: u8) -> Option<Vec<u8>> {
		const STRING: u8 = 3;
		Some(match (kind, index) {
			(1, _) => self.descriptors.device.to_vec(),
			(2, _) => self.descriptors.configuration.clone(),
			// The languages: US English.
			(STRING, 0) => vec![4, STRING, 0x09, 0x04],
			(STRING, _) => {
				let text = self.descriptors.strings.get(usize::from(index) - 1)?;
				let mut string = vec![2 + 2 * text.len() as u8, STRING];
				string.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
				string
			},
			(0x22, _) => self.descriptors.hid_report.to_vec(),
			_ => return None,
		})
	}

	/// Mute (which does nothing) and the volume.
	fn sound_setting(&mut self, request: u8, setting: u8, unit: u8, data: &[u8]) -> Option<Vec<u8>> {
		const MUTE: u8 = 1;
		const VOLUME: u8 = 2;
		let index = FEATURE_UNITS.iter().position(|known| *known == unit)?;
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

#[cfg(test)]
mod tests {
	use std::sync::mpsc;

	use super::super::ProfileKind;
	use super::super::change;
	use super::super::tests::{descriptors, shared};
	use super::*;

	const INTERVAL: Duration = Duration::from_millis(4);

	/// The driver's side of the socket.
	struct Driver(UnixStream);

	impl Driver {
		/// A device, and the feedback of its pad.
		fn new(kind: ProfileKind) -> (Self, mpsc::Receiver<Feedback>, std::thread::JoinHandle<Result<()>>) {
			let (driver, ours) = UnixStream::pair().unwrap();
			driver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
			let (pad, feedback) = shared(kind);
			let descriptors = descriptors(kind);
			let thread = std::thread::spawn(move || serve(&ours, &pad, &descriptors, INTERVAL));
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
		let (mut driver, _feedback, _) = Driver::new(ProfileKind::DualSense);
		// The kernel first asks for the start of the configuration.
		driver.submit(1, 0, true, 9, [0x80, 6, 0, 2, 0, 0, 9, 0]);
		let (header, configuration) = driver.answer(9);
		assert_eq!(header, [3, 1, 0, 9]);
		assert_eq!(configuration, descriptors(ProfileKind::DualSense).configuration[..9]);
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
		let (mut driver, feedback, _) = Driver::new(ProfileKind::DualSense);
		let start = Instant::now();
		for number in 1..=5 {
			driver.submit(number, 4, true, 64, [0; 8]);
			let (header, report) = driver.answer(64);
			assert_eq!((header, report[0]), ([3, number as i32, 0, 64], 0x01));
		}
		// The device can be up to one report ahead of `start`.
		assert!(start.elapsed() >= 3 * INTERVAL);

		driver.submit(6, 3, false, 48, [0; 8]);
		let mut output = [0; 48];
		(output[0], output[1], output[3]) = (0x02, 0x01, 0xFF);
		driver.0.write_all(&output).unwrap();
		assert_eq!(driver.answer(0).0, [3, 6, 0, 48]);
		assert!(matches!(feedback.recv().unwrap(), Feedback::Rumble { .. }));
	}

	#[test]
	fn a_request_can_be_cancelled() {
		let (mut driver, _feedback, _) = Driver::new(ProfileKind::DualSense);
		// The device needs 4 ms for each, so it does not get to the last one.
		const LAST: u32 = 100;
		for number in 1..=LAST {
			driver.submit(number, 4, true, 64, [0; 8]);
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
		let (driver, _feedback, device) = Driver::new(ProfileKind::DualSense);
		drop(driver);
		assert!(device.join().unwrap().is_err());
	}

	#[test]
	fn a_command_gets_its_answer_before_the_state() {
		let (mut driver, _feedback, _) = Driver::new(ProfileKind::SwitchPro);
		driver.submit(1, 2, false, 2, [0; 8]);
		driver.0.write_all(&[0x80, 0x02]).unwrap();
		assert_eq!(driver.answer(0).0, [3, 1, 0, 2]);
		for (number, start) in [(2, [0x81, 0x02]), (3, [0x30, 0x00])] {
			driver.submit(number, 1, true, 64, [0; 8]);
			assert_eq!(driver.answer(64).1[..2], start);
		}
	}

	#[test]
	fn each_change_is_a_report_of_its_own_right_away() {
		let (driver, ours) = UnixStream::pair().unwrap();
		driver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		let mut driver = Driver(driver);
		let (pad, _feedback) = shared(ProfileKind::SwitchPro);
		let (outbox, inner) = (pad.outbox.clone(), pad.inner.clone());
		let press = |buttons| change(&inner, &outbox, |state| state.buttons = buttons);
		// Nobody has the pad open yet.
		press(0x2000);
		press(0);
		let minute = Duration::from_secs(60);
		std::thread::spawn(move || serve(&ours, &pad, &descriptors(ProfileKind::SwitchPro), minute));
		let mut report = |number| {
			driver.submit(number, 1, true, 64, [0; 8]);
			driver.answer(64).1[3]
		};
		assert_eq!(report(1), 0);
		// A short press between two requests of the driver.
		press(0x1000);
		press(0);
		assert_eq!([report(2), report(3)], [0x04, 0]);
	}

	#[test]
	fn a_feature_report_can_be_set_and_read() {
		let (mut driver, _feedback, _) = Driver::new(ProfileKind::SteamController);
		// Steam asks for the attributes.
		driver.submit(1, 0, false, 3, [0x21, 0x09, 1, 3, 0, 0, 3, 0]);
		driver.0.write_all(&[0x01, 0x83, 0x00]).unwrap();
		assert_eq!(driver.answer(0).0, [3, 1, 0, 3]);
		driver.submit(2, 0, true, 64, [0xA1, 0x01, 1, 3, 0, 0, 64, 0]);
		assert_eq!(driver.answer(64).1[..3], [0x01, 0x83, 25]);
		// The pad has no report 2.
		driver.submit(3, 0, true, 64, [0xA1, 0x01, 2, 3, 0, 0, 64, 0]);
		assert_eq!(driver.answer(0).0, [3, 3, -libc::EPIPE, 0]);
	}

	#[test]
	fn the_descriptors_agree() {
		for kind in [
			ProfileKind::DualSense,
			ProfileKind::DualShock4,
			ProfileKind::SwitchPro,
			ProfileKind::SteamController,
		] {
			let descriptors = descriptors(kind);
			let configuration = &descriptors.configuration;
			assert_eq!(usize::from(configuration[2]), configuration.len());
			// The HID descriptor, right after its interface.
			let interface = [9, 0x04, descriptors.hid_interface, 0, 2, 3, 0, 0, 0, 9, 0x21];
			let hid = configuration.windows(11).position(|bytes| bytes == interface).unwrap() + 9;
			let size = u16::from_le_bytes([configuration[hid + 7], configuration[hid + 8]]);
			assert_eq!(usize::from(size), descriptors.hid_report.len());
			let endpoints = [descriptors.hid_in as u8 | 0x80, descriptors.hid_out as u8];
			assert_eq!([configuration[hid + 11], configuration[hid + 18]], endpoints);
			// The last string that the device names is the last one that it has.
			let named = descriptors.device[14..17].iter().max().unwrap();
			assert_eq!(usize::from(*named), descriptors.strings.len());
		}
	}

	#[test]
	fn keeps_the_volume() {
		let (pad, _feedback) = shared(ProfileKind::DualSense);
		let descriptors = descriptors(ProfileKind::DualSense);
		let mut device = Device {
			pad: &pad,
			descriptors: &descriptors,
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
