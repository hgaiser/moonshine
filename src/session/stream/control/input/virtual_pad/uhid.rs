//! The uhid transport: a HID device that this process implements, through `/dev/uhid`.
//!
//! The kernel exchanges `struct uhid_event` (`linux/uhid.h`, packed, native endian) with
//! plain `read` and `write` calls, so this module builds and parses the events as byte buffers at
//! fixed offsets and needs no `unsafe`.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

/// The size of `struct uhid_event`: the event type and the union, whose largest member is
/// `uhid_create2_req`. The union is padded to 8 bytes (the legacy request holds a pointer).
pub(super) const EVENT_SIZE: usize = 4 + CREATE2_SIZE.next_multiple_of(8);

/// The largest report that one event can carry (`UHID_DATA_MAX`).
pub(super) const DATA_MAX: usize = 4096;

const CREATE2_SIZE: usize = 128 + 64 + 64 + 2 + 2 + 4 + 4 + 4 + 4 + DATA_MAX;

// Event types (`enum uhid_event_type`).
const DESTROY: u32 = 1;
const START: u32 = 2;
const STOP: u32 = 3;
const OPEN: u32 = 4;
const CLOSE: u32 = 5;
const OUTPUT: u32 = 6;
const GET_REPORT: u32 = 9;
const GET_REPORT_REPLY: u32 = 10;
const CREATE2: u32 = 11;
const INPUT2: u32 = 12;
const SET_REPORT: u32 = 13;
const SET_REPORT_REPLY: u32 = 14;

/// `BUS_USB` from `linux/input.h`.
pub(super) const BUS_USB: u16 = 0x03;
/// `BUS_BLUETOOTH` from `linux/input.h`.
pub(super) const BUS_BLUETOOTH: u16 = 0x05;

/// What the kernel needs to create a device.
#[derive(Clone, Debug)]
pub(super) struct DeviceInfo<'a> {
	pub name: &'a str,
	pub phys: &'a str,
	pub uniq: &'a str,
	pub bus: u16,
	pub vendor: u32,
	pub product: u32,
	pub version: u32,
	pub descriptor: &'a [u8],
}

/// An event from the kernel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
	Start,
	Stop,
	Open,
	Close,
	/// An output report (`hid_hw_output_report` or `hid_hw_raw_request` of an output report).
	Output(Vec<u8>),
	/// A request for a feature report: answer with [`get_report_reply`].
	GetReport {
		id: u32,
		number: u8,
	},
	/// A feature or output report the driver sets: answer with [`set_report_reply`].
	SetReport {
		id: u32,
		number: u8,
		data: Vec<u8>,
	},
	/// An event this module does not handle.
	Other(u32),
}

fn connect_broker(path: &Path) -> std::io::Result<OwnedFd> {
	use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};
	let fd = socket_with(
		AddressFamily::UNIX,
		SocketType::SEQPACKET,
		SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
		None,
	)?;
	connect(&fd, &SocketAddrUnix::new(path)?)?;
	Ok(fd)
}

/// Each pad uses one UHID device or one broker connection.
/// A seqpacket socket preserves the kernel protocol’s one-event-per-write framing.
pub(super) fn open() -> std::io::Result<OwnedFd> {
	if let Some(path) = std::env::var_os("MOONSHINE_UHID_SOCKET") {
		return connect_broker(Path::new(&path));
	}
	Ok(rustix::fs::open(
		"/dev/uhid",
		OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK,
		Mode::empty(),
	)?)
}

/// Write one event. The kernel takes an event in one `write`.
pub(super) fn write(fd: &OwnedFd, event: &[u8]) -> std::io::Result<()> {
	let written = rustix::io::write(fd, event)?;
	if written != event.len() {
		return Err(std::io::Error::other("short write to /dev/uhid"));
	}
	Ok(())
}

/// Read one event, or `None` if no event is waiting.
pub(super) fn read(fd: &OwnedFd) -> std::io::Result<Option<Event>> {
	let mut buffer = vec![0u8; EVENT_SIZE];
	match rustix::io::read(fd, &mut buffer) {
		Ok(0) => Err(std::io::ErrorKind::UnexpectedEof.into()),
		Ok(n) => Ok(Some(parse(&buffer[..n]))),
		Err(rustix::io::Errno::AGAIN) => Ok(None),
		Err(e) => Err(e.into()),
	}
}

fn put(buffer: &mut [u8], offset: usize, bytes: &[u8]) {
	buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
}

/// Copy a string into a fixed, NUL-terminated field.
fn put_str(buffer: &mut [u8], offset: usize, size: usize, value: &str) {
	let bytes = value.as_bytes();
	let len = bytes.len().min(size - 1);
	put(buffer, offset, &bytes[..len]);
}

fn event(kind: u32) -> Vec<u8> {
	let mut buffer = vec![0u8; EVENT_SIZE];
	put(&mut buffer, 0, &kind.to_ne_bytes());
	buffer
}

/// `UHID_CREATE2`.
pub(super) fn create2(info: &DeviceInfo) -> Vec<u8> {
	let mut buffer = event(CREATE2);
	put_str(&mut buffer, 4, 128, info.name);
	put_str(&mut buffer, 132, 64, info.phys);
	put_str(&mut buffer, 196, 64, info.uniq);
	let descriptor = &info.descriptor[..info.descriptor.len().min(DATA_MAX)];
	put(&mut buffer, 260, &(descriptor.len() as u16).to_ne_bytes());
	put(&mut buffer, 262, &info.bus.to_ne_bytes());
	put(&mut buffer, 264, &info.vendor.to_ne_bytes());
	put(&mut buffer, 268, &info.product.to_ne_bytes());
	put(&mut buffer, 272, &info.version.to_ne_bytes());
	// Country (276) stays 0.
	put(&mut buffer, 280, descriptor);
	buffer
}

/// `UHID_DESTROY`.
pub(super) fn destroy() -> Vec<u8> {
	event(DESTROY)
}

/// `UHID_INPUT2` with an input report.
pub(super) fn input2(report: &[u8]) -> Vec<u8> {
	let report = &report[..report.len().min(DATA_MAX)];
	let mut buffer = event(INPUT2);
	put(&mut buffer, 4, &(report.len() as u16).to_ne_bytes());
	put(&mut buffer, 6, report);
	buffer
}

/// `UHID_GET_REPORT_REPLY`: the report, or an errno.
pub(super) fn get_report_reply(id: u32, report: Result<&[u8], u16>) -> Vec<u8> {
	let mut buffer = event(GET_REPORT_REPLY);
	put(&mut buffer, 4, &id.to_ne_bytes());
	match report {
		Ok(report) => {
			let report = &report[..report.len().min(DATA_MAX)];
			put(&mut buffer, 10, &(report.len() as u16).to_ne_bytes());
			put(&mut buffer, 12, report);
		},
		Err(errno) => put(&mut buffer, 8, &errno.to_ne_bytes()),
	}
	buffer
}

/// `UHID_SET_REPORT_REPLY`.
pub(super) fn set_report_reply(id: u32, errno: u16) -> Vec<u8> {
	let mut buffer = event(SET_REPORT_REPLY);
	put(&mut buffer, 4, &id.to_ne_bytes());
	put(&mut buffer, 8, &errno.to_ne_bytes());
	buffer
}

fn u16_at(buffer: &[u8], offset: usize) -> u16 {
	buffer
		.get(offset..offset + 2)
		.map_or(0, |b| u16::from_ne_bytes([b[0], b[1]]))
}

fn u32_at(buffer: &[u8], offset: usize) -> u32 {
	buffer
		.get(offset..offset + 4)
		.map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}

fn data_at(buffer: &[u8], offset: usize, size: u16) -> Vec<u8> {
	let size = usize::from(size).min(DATA_MAX);
	let end = (offset + size).min(buffer.len());
	buffer.get(offset..end).map(<[u8]>::to_vec).unwrap_or_default()
}

/// Parse an event that the kernel sent.
pub(super) fn parse(buffer: &[u8]) -> Event {
	let kind = u32_at(buffer, 0);
	match kind {
		START => Event::Start,
		STOP => Event::Stop,
		OPEN => Event::Open,
		CLOSE => Event::Close,
		// struct uhid_output_req { data[4096]; u16 size; u8 rtype; }
		OUTPUT => Event::Output(data_at(buffer, 4, u16_at(buffer, 4 + DATA_MAX))),
		// struct uhid_get_report_req { u32 id; u8 rnum; u8 rtype; }
		GET_REPORT => Event::GetReport {
			id: u32_at(buffer, 4),
			number: buffer.get(8).copied().unwrap_or(0),
		},
		// struct uhid_set_report_req { u32 id; u8 rnum; u8 rtype; u16 size; data[4096]; }
		SET_REPORT => Event::SetReport {
			id: u32_at(buffer, 4),
			number: buffer.get(8).copied().unwrap_or(0),
			data: data_at(buffer, 12, u16_at(buffer, 10)),
		},
		other => Event::Other(other),
	}
}

/// The nodes of the uhid device whose `phys` is `phys`: its `hidraw` node and the event and
/// joystick nodes of every input device that a driver made for it.
pub(super) fn nodes(phys: &str) -> Vec<String> {
	let mut nodes = Vec::new();
	let Ok(entries) = std::fs::read_dir("/sys/devices/virtual/misc/uhid") else {
		return nodes;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		let Ok(uevent) = std::fs::read_to_string(path.join("uevent")) else {
			continue;
		};
		if !uevent.lines().any(|line| line.strip_prefix("HID_PHYS=") == Some(phys)) {
			continue;
		}
		nodes.extend(
			children(&path.join("hidraw"))
				.into_iter()
				.filter_map(|p| node_name(&p, "hidraw")),
		);
		for input in children(&path.join("input")) {
			for child in children(&input) {
				nodes.extend(node_name(&child, "event").or_else(|| node_name(&child, "js")));
			}
		}
	}
	nodes.sort();
	nodes
}

fn children(path: &Path) -> Vec<PathBuf> {
	std::fs::read_dir(path)
		.map(|entries| entries.flatten().map(|e| e.path()).collect())
		.unwrap_or_default()
}

fn node_name(path: &Path, prefix: &str) -> Option<String> {
	let name = path.file_name()?.to_str()?;
	if !name.starts_with(prefix) {
		return None;
	}
	Some(match prefix {
		"hidraw" => format!("/dev/{name}"),
		_ => format!("/dev/input/{name}"),
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn broker_preserves_event_boundaries_and_reports_disconnect() {
		use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("pad");
		assert!(connect_broker(&path).is_err());
		let listener = net::socket(AddressFamily::UNIX, SocketType::SEQPACKET, None).unwrap();
		net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
		net::listen(&listener, 1).unwrap();
		let pad = connect_broker(&path).unwrap();
		let peer = net::accept(&listener).unwrap();
		drop(listener);
		assert!(read(&pad).unwrap().is_none());
		let packet = destroy();
		write(&pad, &packet).unwrap();
		write(&pad, &packet).unwrap();
		let mut buf = vec![0; 2 * EVENT_SIZE];
		for _ in 0..2 {
			assert_eq!(rustix::io::read(&peer, &mut buf).unwrap(), EVENT_SIZE);
			assert_eq!(&buf[..EVENT_SIZE], &packet[..]);
		}
		drop(peer);
		assert!(matches!(read(&pad),Err(e) if e.kind()==std::io::ErrorKind::UnexpectedEof));
	}

	#[test]
	fn event_size_matches_the_kernel() {
		// sizeof(struct uhid_event) on Linux.
		assert_eq!(EVENT_SIZE, 4380);
	}

	#[test]
	fn create2_puts_fields_at_their_offsets() {
		let info = DeviceInfo {
			name: "pad",
			phys: "moonshine/x/0",
			uniq: "00:11:22:33:00:00",
			bus: BUS_BLUETOOTH,
			vendor: 0x054c,
			product: 0x0ce6,
			version: 0x8111,
			descriptor: &[0x05, 0x01, 0xc0],
		};
		let buffer = create2(&info);
		assert_eq!(buffer.len(), EVENT_SIZE);
		assert_eq!(&buffer[0..4], &11u32.to_ne_bytes());
		assert_eq!(&buffer[4..8], b"pad\0");
		assert_eq!(&buffer[132..146], b"moonshine/x/0\0");
		assert_eq!(&buffer[196..214], b"00:11:22:33:00:00\0");
		assert_eq!(&buffer[260..262], &3u16.to_ne_bytes());
		assert_eq!(&buffer[262..264], &5u16.to_ne_bytes());
		assert_eq!(&buffer[264..268], &0x054cu32.to_ne_bytes());
		assert_eq!(&buffer[268..272], &0x0ce6u32.to_ne_bytes());
		assert_eq!(&buffer[272..276], &0x8111u32.to_ne_bytes());
		assert_eq!(&buffer[276..280], &[0, 0, 0, 0]);
		assert_eq!(&buffer[280..284], &[0x05, 0x01, 0xc0, 0x00]);
	}

	#[test]
	fn input2_and_replies() {
		let buffer = input2(&[0x31, 0x00, 0x80]);
		assert_eq!(&buffer[0..9], &[12, 0, 0, 0, 3, 0, 0x31, 0x00, 0x80]);

		let buffer = get_report_reply(7, Ok(&[0x05, 0xaa]));
		assert_eq!(&buffer[0..14], &[10, 0, 0, 0, 7, 0, 0, 0, 0, 0, 2, 0, 0x05, 0xaa]);
		let buffer = get_report_reply(8, Err(22));
		assert_eq!(&buffer[0..12], &[10, 0, 0, 0, 8, 0, 0, 0, 22, 0, 0, 0]);

		let buffer = set_report_reply(9, 0);
		assert_eq!(&buffer[0..10], &[14, 0, 0, 0, 9, 0, 0, 0, 0, 0]);
	}

	#[test]
	fn parses_kernel_events() {
		let mut buffer = vec![0u8; EVENT_SIZE];
		buffer[0] = 6;
		buffer[4..7].copy_from_slice(&[0x02, 0x01, 0x02]);
		buffer[4 + DATA_MAX..4 + DATA_MAX + 2].copy_from_slice(&3u16.to_ne_bytes());
		assert_eq!(parse(&buffer), Event::Output(vec![0x02, 0x01, 0x02]));

		let mut buffer = vec![0u8; EVENT_SIZE];
		buffer[0] = 9;
		buffer[4..8].copy_from_slice(&42u32.to_ne_bytes());
		buffer[8] = 0x05;
		assert_eq!(parse(&buffer), Event::GetReport { id: 42, number: 0x05 });

		let mut buffer = vec![0u8; EVENT_SIZE];
		buffer[0] = 13;
		buffer[4..8].copy_from_slice(&3u32.to_ne_bytes());
		buffer[8] = 0x01;
		buffer[10..12].copy_from_slice(&2u16.to_ne_bytes());
		buffer[12..14].copy_from_slice(&[0x01, 0x30]);
		assert_eq!(
			parse(&buffer),
			Event::SetReport {
				id: 3,
				number: 1,
				data: vec![0x01, 0x30]
			}
		);

		assert_eq!(parse(&2u32.to_ne_bytes()), Event::Start);
		assert_eq!(parse(&4u32.to_ne_bytes()), Event::Open);
	}
}
