// SPDX-License-Identifier: MIT
// USB/IP wire protocol (server side, and the other side for the tests), from Documentation/usb/usbip_protocol.rst
// in the Linux kernel. Integer fields are big-endian on the wire, except the
// SETUP packet (little-endian, USB format), which stays a byte array. Every
// structure is encoded and decoded field by field at fixed offsets: no
// transmute, no packed layout.

pub const CMD_SUBMIT: u32 = 0x1;
pub const CMD_UNLINK: u32 = 0x2;
pub const RET_SUBMIT: u32 = 0x3;
pub const RET_UNLINK: u32 = 0x4;

pub const DIR_OUT: u32 = 0;
pub const DIR_IN: u32 = 1;

pub const HEADER_BASIC_LEN: usize = 20;
pub const HEADER_BODY_LEN: usize = 28;
pub const HEADER_LEN: usize = 48;
pub const ISO_DESCRIPTOR_LEN: usize = 16;

const _: () = assert!(HEADER_BASIC_LEN + HEADER_BODY_LEN == HEADER_LEN);

/// Copies `N` bytes at `at`. The caller guarantees the bounds.
fn get<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
	b[at..at + N].try_into().expect("length checked by the caller")
}

fn u32_at(b: &[u8], at: usize) -> u32 {
	u32::from_be_bytes(get(b, at))
}

fn i32_at(b: &[u8], at: usize) -> i32 {
	i32::from_be_bytes(get(b, at))
}

/// Common part of every URB message (20 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeaderBasic {
	pub command: u32,
	pub seqnum: u32,
	pub devid: u32,
	pub direction: u32,
	pub ep: u32,
}

impl HeaderBasic {
	pub fn to_bytes(self) -> [u8; HEADER_BASIC_LEN] {
		let mut b = [0; HEADER_BASIC_LEN];
		b[0..4].copy_from_slice(&self.command.to_be_bytes());
		b[4..8].copy_from_slice(&self.seqnum.to_be_bytes());
		b[8..12].copy_from_slice(&self.devid.to_be_bytes());
		b[12..16].copy_from_slice(&self.direction.to_be_bytes());
		b[16..20].copy_from_slice(&self.ep.to_be_bytes());
		b
	}

	pub fn from_bytes(b: &[u8; HEADER_BASIC_LEN]) -> Self {
		Self {
			command: u32_at(b, 0),
			seqnum: u32_at(b, 4),
			devid: u32_at(b, 8),
			direction: u32_at(b, 12),
			ep: u32_at(b, 16),
		}
	}
}

/// CMD_SUBMIT body (28 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CmdSubmit {
	pub transfer_flags: u32,
	pub transfer_buffer_length: i32,
	pub start_frame: i32,
	pub number_of_packets: i32,
	pub interval: i32,
	/// Raw USB SETUP packet (little-endian fields, not converted).
	pub setup: [u8; 8],
}

impl CmdSubmit {
	#[cfg(test)]
	pub fn to_body(self) -> [u8; HEADER_BODY_LEN] {
		let mut b = [0; HEADER_BODY_LEN];
		b[0..4].copy_from_slice(&self.transfer_flags.to_be_bytes());
		b[4..8].copy_from_slice(&self.transfer_buffer_length.to_be_bytes());
		b[8..12].copy_from_slice(&self.start_frame.to_be_bytes());
		b[12..16].copy_from_slice(&self.number_of_packets.to_be_bytes());
		b[16..20].copy_from_slice(&self.interval.to_be_bytes());
		b[20..28].copy_from_slice(&self.setup);
		b
	}

	pub fn from_body(b: &[u8; HEADER_BODY_LEN]) -> Self {
		Self {
			transfer_flags: u32_at(b, 0),
			transfer_buffer_length: i32_at(b, 4),
			start_frame: i32_at(b, 8),
			number_of_packets: i32_at(b, 12),
			interval: i32_at(b, 16),
			setup: get(b, 20),
		}
	}
}

/// RET_SUBMIT body (28 bytes, the last 8 bytes are padding).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetSubmit {
	pub status: i32,
	pub actual_length: i32,
	pub start_frame: i32,
	pub number_of_packets: i32,
	pub error_count: i32,
}

impl RetSubmit {
	pub fn to_body(self) -> [u8; HEADER_BODY_LEN] {
		let mut b = [0; HEADER_BODY_LEN];
		b[0..4].copy_from_slice(&self.status.to_be_bytes());
		b[4..8].copy_from_slice(&self.actual_length.to_be_bytes());
		b[8..12].copy_from_slice(&self.start_frame.to_be_bytes());
		b[12..16].copy_from_slice(&self.number_of_packets.to_be_bytes());
		b[16..20].copy_from_slice(&self.error_count.to_be_bytes());
		b
	}

	#[cfg(test)]
	pub fn from_body(b: &[u8; HEADER_BODY_LEN]) -> Self {
		Self {
			status: i32_at(b, 0),
			actual_length: i32_at(b, 4),
			start_frame: i32_at(b, 8),
			number_of_packets: i32_at(b, 12),
			error_count: i32_at(b, 16),
		}
	}
}

/// CMD_UNLINK body: the seqnum of the URB to cancel, then padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CmdUnlink {
	pub seqnum: u32,
}

impl CmdUnlink {
	#[cfg(test)]
	pub fn to_body(self) -> [u8; HEADER_BODY_LEN] {
		let mut b = [0; HEADER_BODY_LEN];
		b[0..4].copy_from_slice(&self.seqnum.to_be_bytes());
		b
	}

	pub fn from_body(b: &[u8; HEADER_BODY_LEN]) -> Self {
		Self { seqnum: u32_at(b, 0) }
	}
}

/// RET_UNLINK body: status (0, or -ECONNRESET when the URB was cancelled), then padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetUnlink {
	pub status: i32,
}

impl RetUnlink {
	pub fn to_body(self) -> [u8; HEADER_BODY_LEN] {
		let mut b = [0; HEADER_BODY_LEN];
		b[0..4].copy_from_slice(&self.status.to_be_bytes());
		b
	}

	#[cfg(test)]
	pub fn from_body(b: &[u8; HEADER_BODY_LEN]) -> Self {
		Self { status: i32_at(b, 0) }
	}
}

/// Full URB header (48 bytes): the common part, then a body whose meaning
/// depends on `base.command`. The body is kept as raw bytes; the accessors
/// decode it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
	pub base: HeaderBasic,
	pub body: [u8; HEADER_BODY_LEN],
}

impl Header {
	pub fn to_bytes(self) -> [u8; HEADER_LEN] {
		let mut b = [0; HEADER_LEN];
		b[..HEADER_BASIC_LEN].copy_from_slice(&self.base.to_bytes());
		b[HEADER_BASIC_LEN..].copy_from_slice(&self.body);
		b
	}

	pub fn from_bytes(b: &[u8; HEADER_LEN]) -> Self {
		Self {
			base: HeaderBasic::from_bytes(&get(b, 0)),
			body: get(b, HEADER_BASIC_LEN),
		}
	}

	pub fn cmd_submit(&self) -> CmdSubmit {
		CmdSubmit::from_body(&self.body)
	}

	#[cfg(test)]
	pub fn ret_submit(&self) -> RetSubmit {
		RetSubmit::from_body(&self.body)
	}

	pub fn cmd_unlink(&self) -> CmdUnlink {
		CmdUnlink::from_body(&self.body)
	}

	#[cfg(test)]
	pub fn ret_unlink(&self) -> RetUnlink {
		RetUnlink::from_body(&self.body)
	}
}

/// One isochronous packet descriptor (16 bytes, all fields big-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IsoPacketDescriptor {
	pub offset: u32,
	pub length: u32,
	pub actual_length: u32,
	pub status: u32,
}

impl IsoPacketDescriptor {
	pub fn to_bytes(self) -> [u8; ISO_DESCRIPTOR_LEN] {
		let mut b = [0; ISO_DESCRIPTOR_LEN];
		b[0..4].copy_from_slice(&self.offset.to_be_bytes());
		b[4..8].copy_from_slice(&self.length.to_be_bytes());
		b[8..12].copy_from_slice(&self.actual_length.to_be_bytes());
		b[12..16].copy_from_slice(&self.status.to_be_bytes());
		b
	}

	pub fn from_bytes(b: &[u8; ISO_DESCRIPTOR_LEN]) -> Self {
		Self {
			offset: u32_at(b, 0),
			length: u32_at(b, 4),
			actual_length: u32_at(b, 8),
			status: u32_at(b, 12),
		}
	}
}

/// Encodes isochronous descriptors back to back.
pub fn encode_iso(iso: &[IsoPacketDescriptor]) -> Vec<u8> {
	iso.iter().flat_map(|packet| packet.to_bytes()).collect()
}

/// Decodes isochronous descriptors; a trailing partial descriptor is ignored.
pub fn decode_iso(b: &[u8]) -> Vec<IsoPacketDescriptor> {
	b.as_chunks::<ISO_DESCRIPTOR_LEN>()
		.0
		.iter()
		.map(IsoPacketDescriptor::from_bytes)
		.collect()
}

/// RET_SUBMIT message: header, then the IN data, then the isochronous descriptors.
pub fn encode_ret_submit(
	seqnum: u32,
	status: i32,
	actual_length: i32,
	start_frame: i32,
	number_of_packets: i32,
	data: &[u8],
	iso: &[IsoPacketDescriptor],
) -> Vec<u8> {
	let header = Header {
		base: HeaderBasic {
			command: RET_SUBMIT,
			seqnum,
			..HeaderBasic::default()
		},
		body: RetSubmit {
			status,
			actual_length,
			start_frame,
			number_of_packets,
			error_count: 0,
		}
		.to_body(),
	};
	let mut out = Vec::with_capacity(HEADER_LEN + data.len() + iso.len() * ISO_DESCRIPTOR_LEN);
	out.extend_from_slice(&header.to_bytes());
	out.extend_from_slice(data);
	out.extend_from_slice(&encode_iso(iso));
	out
}

/// RET_UNLINK message (48 bytes).
pub fn encode_ret_unlink(seqnum: u32, status: i32) -> [u8; HEADER_LEN] {
	Header {
		base: HeaderBasic {
			command: RET_UNLINK,
			seqnum,
			..HeaderBasic::default()
		},
		body: RetUnlink { status }.to_body(),
	}
	.to_bytes()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cmd_submit_layout_and_round_trip() {
		let c = CmdSubmit {
			transfer_flags: 0x0102,
			transfer_buffer_length: 64,
			start_frame: -1,
			number_of_packets: 8,
			interval: 4,
			setup: [0x80, 0x06, 0x00, 0x02, 0, 0, 0xff, 0x00],
		};
		let b = c.to_body();
		assert_eq!(&b[0..4], &[0, 0, 1, 2]);
		assert_eq!(&b[4..8], &[0, 0, 0, 64]);
		assert_eq!(&b[8..12], &[0xff; 4]);
		// SETUP stays in USB byte order.
		assert_eq!(&b[20..28], &c.setup);
		assert_eq!(CmdSubmit::from_body(&b), c);
	}

	#[test]
	fn ret_submit_negative_status_is_twos_complement_be() {
		let r = RetSubmit {
			status: -libc::EPIPE,
			actual_length: 0,
			start_frame: 0,
			number_of_packets: 0,
			error_count: 0,
		};
		assert_eq!(&r.to_body()[0..4], &[0xff, 0xff, 0xff, 0xe0]);
		assert_eq!(RetSubmit::from_body(&r.to_body()), r);
	}

	#[test]
	fn header_round_trip_keeps_body_bytes() {
		let mut body = [0u8; HEADER_BODY_LEN];
		body[0..4].copy_from_slice(&7u32.to_be_bytes());
		let h = Header {
			base: HeaderBasic {
				command: CMD_UNLINK,
				seqnum: 0x0102_0304,
				devid: 0x0001_0001,
				direction: DIR_IN,
				ep: 2,
			},
			body,
		};
		let b = h.to_bytes();
		assert_eq!(&b[0..4], &[0, 0, 0, 2]);
		assert_eq!(&b[4..8], &[1, 2, 3, 4]);
		assert_eq!(&b[12..16], &[0, 0, 0, 1]);
		assert_eq!(&b[16..20], &[0, 0, 0, 2]);
		let back = Header::from_bytes(&b);
		assert_eq!(back, h);
		assert_eq!(back.cmd_unlink().seqnum, 7);
	}

	#[test]
	fn iso_descriptors_round_trip() {
		let iso = [
			IsoPacketDescriptor {
				offset: 0,
				length: 384,
				actual_length: 384,
				status: 0,
			},
			IsoPacketDescriptor {
				offset: 384,
				length: 192,
				actual_length: 0,
				status: 5,
			},
		];
		let bytes = encode_iso(&iso);
		assert_eq!(bytes.len(), 2 * ISO_DESCRIPTOR_LEN);
		assert_eq!(&bytes[4..8], &[0, 0, 0x01, 0x80]);
		assert_eq!(decode_iso(&bytes), iso);
		// A trailing partial descriptor is ignored.
		assert_eq!(decode_iso(&bytes[..20]).len(), 1);
	}

	#[test]
	fn ret_submit_message_layout() {
		let iso = [IsoPacketDescriptor {
			offset: 0,
			length: 4,
			actual_length: 4,
			status: 0,
		}];
		let m = encode_ret_submit(9, 0, 4, 0, 1, &[1, 2, 3, 4], &iso);
		assert_eq!(m.len(), HEADER_LEN + 4 + ISO_DESCRIPTOR_LEN);
		let h = Header::from_bytes(m[..HEADER_LEN].try_into().unwrap());
		assert_eq!(h.base.command, RET_SUBMIT);
		assert_eq!(h.base.seqnum, 9);
		assert_eq!(h.base.devid, 0);
		assert_eq!(h.ret_submit().actual_length, 4);
		assert_eq!(h.ret_submit().number_of_packets, 1);
		assert_eq!(&m[HEADER_LEN..HEADER_LEN + 4], &[1, 2, 3, 4]);
		assert_eq!(decode_iso(&m[HEADER_LEN + 4..]), iso);
	}

	#[test]
	fn ret_unlink_message_layout() {
		let m = encode_ret_unlink(3, -libc::ECONNRESET);
		assert_eq!(&m[0..4], &RET_UNLINK.to_be_bytes());
		assert_eq!(&m[4..8], &3u32.to_be_bytes());
		let h = Header::from_bytes(&m);
		assert_eq!(h.ret_unlink().status, -libc::ECONNRESET);
		assert!(m[24..].iter().all(|&x| x == 0));
	}
}
