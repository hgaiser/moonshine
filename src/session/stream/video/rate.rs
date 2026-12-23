//! Changes to a running stream's bitrate and frame rate, which a client asks for with control
//! message 0x553C.
//!
//! The control stream parses a request and hands it to the encode loop with
//! [`super::VideoStreamHandle::change_rate`]; the loop applies it between frames and answers with
//! a [`RateResult`], which the control stream sends back with the request's serial.
//!
//! A bitrate is in the unit the client launched with: the bitrate its user picked
//! (`x-ml-video.configuredBitrateKbps`), from which the encoder gets its share as at launch.

use tokio::sync::oneshot;

/// Control message type of a request and its result.
pub const RATE_CHANGE_MESSAGE: u16 = 0x553C;

/// The lowest bitrate a request may set, in kb/s.
pub const MIN_BITRATE_KBPS: u32 = 500;

/// The frame rates a request may set, in millihertz.
pub const FRAME_RATES_MILLIHZ: std::ops::RangeInclusive<u32> = 10_000..=500_000;

/// What happened to one value of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
	/// The request did not ask to change it.
	Unchanged = 0,
	/// Set as asked.
	Applied = 1,
	/// Set, to the nearest value the host allows.
	Clamped = 2,
	/// Not set.
	Refused = 3,
}

/// Why a value is not what was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Reason {
	None = 0,
	/// The value is out of range.
	Invalid = 1,
	/// Out of the range the host allows.
	HostLimit = 4,
	/// Out of the range the encoder allows.
	EncoderLimit = 5,
	/// The encoder failed to take the value.
	EncoderFailed = 6,
}

/// One value's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
	pub status: Status,
	pub reason: Reason,
}

impl Outcome {
	pub const UNCHANGED: Self = Self::new(Status::Unchanged, Reason::None);
	pub const APPLIED: Self = Self::new(Status::Applied, Reason::None);

	pub const fn new(status: Status, reason: Reason) -> Self {
		Self { status, reason }
	}
}

/// A request from the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateRequest {
	pub serial: u32,
	/// 0 leaves the bitrate as it is.
	pub bitrate_kbps: u32,
	/// 0 leaves the frame rate as it is.
	pub fps_millihz: u32,
}

impl RateRequest {
	/// Size of a request on the wire.
	const BYTES: usize = 16;

	/// Parses a request: version u8, reserved u8, reserved u16, serial u32, bitrate_kbps u32,
	/// fps_millihz u32, little-endian. A later version may add bytes after these.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < Self::BYTES || body[0] == 0 {
			return None;
		}
		let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().expect("four bytes"));
		Some(Self {
			serial: word(4),
			bitrate_kbps: word(8),
			fps_millihz: word(12),
		})
	}

	/// Whether the request asks for nothing: it then asks what the stream runs at.
	pub fn is_query(&self) -> bool {
		self.bitrate_kbps == 0 && self.fps_millihz == 0
	}
}

/// The answer to a request: the stream's bitrate and frame rate after it, and what happened to
/// each value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateResult {
	pub bitrate_kbps: u32,
	pub fps_millihz: u32,
	pub bitrate: Outcome,
	pub rate: Outcome,
}

impl RateResult {
	/// The result on the wire: version u8, reserved u8 x3, serial u32, bitrate_kbps u32,
	/// fps_millihz u32, then a status and a reason byte for the bitrate and for the rate.
	pub fn encode(&self, serial: u32) -> Vec<u8> {
		let mut body = Vec::with_capacity(20);
		body.extend([1, 0, 0, 0]);
		body.extend(serial.to_le_bytes());
		body.extend(self.bitrate_kbps.to_le_bytes());
		body.extend(self.fps_millihz.to_le_bytes());
		body.extend([
			self.bitrate.status as u8,
			self.bitrate.reason as u8,
			self.rate.status as u8,
			self.rate.reason as u8,
		]);
		body
	}
}

/// The size and frame rate an encoder is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
	pub width: u32,
	pub height: u32,
	pub fps_millihz: u32,
}

impl Shape {
	/// The shape of the launch.
	pub fn of(context: &super::VideoStreamContext) -> Self {
		Self {
			width: context.width,
			height: context.height,
			fps_millihz: context.fps_millihz,
		}
	}
}

/// A change on its way to the encode loop.
pub(crate) enum StreamChange {
	/// A bitrate and frame rate request (0x553C), with the rate controller's answer to its
	/// bitrate, the bitrate the stream runs at otherwise (the client's unit), and where the
	/// answer goes.
	Rate {
		request: RateRequest,
		bitrate: Option<super::rate_control::ClientBitrate>,
		stream_kbps: u32,
		reply: oneshot::Sender<RateResult>,
	},
	/// A new size and frame rate (0x5532). The compositor makes frames of the new size; the
	/// encoder follows with the first of them.
	Reshape(Shape),
	/// The rate controller's encoder bitrate, in bit/s.
	Plan { encoder_bps: u32 },
	/// The luminance of the client's display changed (0x5531): HDR content that declares no
	/// metadata was made for it.
	DisplayLuminance(Option<ferriscope::DisplayLuminance>),
}

/// The bitrate a request sets, in kb/s of the launch's unit, and how it went: at most the bitrate
/// of the launch, which the encoder's level was chosen for, and at least [`MIN_BITRATE_KBPS`].
pub fn plan_bitrate(requested_kbps: u32, launch_kbps: u32) -> (u32, Outcome) {
	if requested_kbps > launch_kbps {
		(launch_kbps, Outcome::new(Status::Clamped, Reason::EncoderLimit))
	} else if requested_kbps < MIN_BITRATE_KBPS {
		(
			MIN_BITRATE_KBPS.min(launch_kbps),
			Outcome::new(Status::Clamped, Reason::HostLimit),
		)
	} else {
		(requested_kbps, Outcome::APPLIED)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_request_parses() {
		let mut body = vec![1, 0, 0, 0];
		body.extend(7u32.to_le_bytes());
		body.extend(20_000u32.to_le_bytes());
		body.extend(59_940u32.to_le_bytes());
		assert_eq!(
			RateRequest::parse(&body),
			Some(RateRequest {
				serial: 7,
				bitrate_kbps: 20_000,
				fps_millihz: 59_940
			})
		);
		assert_eq!(RateRequest::parse(&body[..15]), None);
		body[0] = 0;
		assert_eq!(RateRequest::parse(&body), None);
	}

	#[test]
	fn a_result_encodes_to_twenty_bytes() {
		let result = RateResult {
			bitrate_kbps: 10_000,
			fps_millihz: 60_000,
			bitrate: Outcome::APPLIED,
			rate: Outcome::new(Status::Refused, Reason::Invalid),
		};
		let body = result.encode(9);
		assert_eq!(body.len(), 20);
		assert_eq!(&body[..4], &[1, 0, 0, 0]);
		assert_eq!(&body[4..8], &9u32.to_le_bytes());
		assert_eq!(&body[8..12], &10_000u32.to_le_bytes());
		assert_eq!(&body[12..16], &60_000u32.to_le_bytes());
		assert_eq!(&body[16..], &[1, 0, 3, 1]);
	}

	#[test]
	fn a_bitrate_stays_within_the_launch_and_the_minimum() {
		assert_eq!(plan_bitrate(10_000, 20_000), (10_000, Outcome::APPLIED));
		assert_eq!(
			plan_bitrate(30_000, 20_000),
			(20_000, Outcome::new(Status::Clamped, Reason::EncoderLimit))
		);
		assert_eq!(
			plan_bitrate(100, 20_000),
			(MIN_BITRATE_KBPS, Outcome::new(Status::Clamped, Reason::HostLimit))
		);
	}
}
