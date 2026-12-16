//! The luminance of the client's display (control message 0x5531, client to host). A client
//! sends it at the start of an HDR stream and again when the stream moves to another display (a
//! window dragged to another screen, a foldable that switches screens), so the apps tone-map for
//! the display that shows them.
//!
//! The message, little-endian, 16 bytes: version u8 (1), flags u8 (bit 0: the display shows HDR
//! now), reserved u16, peak u32 in hundredths of a nit, full-frame level u32 in hundredths of a
//! nit, black level u32 in ten-thousandths of a nit. A peak or full-frame level of 0 is not known.
//! Bytes after these are for later versions.

use crate::extensions::HdrCalibration;

/// Control message type of the client display's luminance.
pub const DISPLAY_CAPS_MESSAGE: u16 = 0x5531;

/// The version this host reads.
const VERSION: u8 = 1;
/// The length of a version 1 message.
const LENGTH: usize = 16;
/// The flag of a display that shows HDR now.
const HDR: u8 = 1;

/// A display luminance message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayCaps {
	/// The display shows HDR now.
	pub hdr: bool,
	/// The peak, in hundredths of a nit; 0 when not known.
	pub max_centinits: u32,
	/// The full-frame level, in hundredths of a nit; 0 when not known.
	pub max_average_centinits: u32,
	/// The black level, in ten-thousandths of a nit.
	pub min_decimillinits: u32,
}

impl DisplayCaps {
	/// The message in `body`, or `None` for another version, a short message or values no display
	/// has: a peak above 0 but outside 1 to 10000 nits, a full-frame level above the peak, or a
	/// black level of 1 nit or more.
	pub fn parse(body: &[u8]) -> Option<Self> {
		let [version, flags, _, _, rest @ ..] = body else {
			return None;
		};
		if *version != VERSION || body.len() < LENGTH {
			return None;
		}
		let word = |at: usize| u32::from_le_bytes([rest[at], rest[at + 1], rest[at + 2], rest[at + 3]]);
		let caps = Self {
			hdr: flags & HDR != 0,
			max_centinits: word(0),
			max_average_centinits: word(4),
			min_decimillinits: word(8),
		};
		let peak_plausible = caps.max_centinits == 0 || (100..=1_000_000).contains(&caps.max_centinits);
		let average_plausible = caps.max_average_centinits == 0
			|| caps.max_centinits == 0
			|| caps.max_average_centinits <= caps.max_centinits;
		(peak_plausible && average_plausible && caps.min_decimillinits < 10_000).then_some(caps)
	}

	/// The display's calibration, or `None` when the message gives none: a display that does not
	/// show HDR now (the stream stays HDR, and the client maps it), or one whose peak is not known.
	pub fn calibration(&self) -> Option<HdrCalibration> {
		if !self.hdr || self.max_centinits == 0 {
			return None;
		}
		let max_fall = (self.max_average_centinits != 0).then(|| self.max_average_centinits.div_ceil(100));
		HdrCalibration::from_values(
			self.max_centinits.div_ceil(100),
			max_fall,
			Some(self.min_decimillinits / 10),
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn message(flags: u8, max: u32, average: u32, min: u32) -> Vec<u8> {
		let mut body = vec![VERSION, flags, 0, 0];
		for value in [max, average, min] {
			body.extend_from_slice(&value.to_le_bytes());
		}
		body
	}

	#[test]
	fn a_measured_display_becomes_its_calibration() {
		let caps = DisplayCaps::parse(&message(HDR, 80_000, 32_000, 500)).unwrap();
		assert_eq!(
			caps.calibration(),
			Some(HdrCalibration {
				min_millinits: 50,
				peak_nits: 800,
				max_fall_nits: 320,
			})
		);
	}

	#[test]
	fn an_unknown_full_frame_level_takes_the_default() {
		let caps = DisplayCaps::parse(&message(HDR, 60_000, 0, 0)).unwrap();
		assert_eq!(
			caps.calibration(),
			Some(HdrCalibration {
				min_millinits: 0,
				peak_nits: 600,
				max_fall_nits: 240,
			})
		);
	}

	#[test]
	fn values_are_clamped_as_at_launch() {
		// 100 nits peak, 0.9 nit black: clamped to 200 nits and 0.5 nit.
		let caps = DisplayCaps::parse(&message(HDR, 10_000, 0, 9_000)).unwrap();
		assert_eq!(
			caps.calibration(),
			Some(HdrCalibration {
				min_millinits: 500,
				peak_nits: 200,
				max_fall_nits: 100,
			})
		);
	}

	#[test]
	fn no_calibration_without_hdr_or_a_peak() {
		let sdr = DisplayCaps::parse(&message(0, 80_000, 32_000, 500)).unwrap();
		assert_eq!(sdr.calibration(), None);
		// The flag alone, as a desktop client sends it when it cannot measure its display.
		let unknown = DisplayCaps::parse(&message(HDR, 0, 0, 0)).unwrap();
		assert_eq!(unknown.calibration(), None);
	}

	#[test]
	fn implausible_or_short_messages_are_refused() {
		assert_eq!(DisplayCaps::parse(&message(HDR, 99, 0, 0)), None);
		assert_eq!(DisplayCaps::parse(&message(HDR, 1_000_001, 0, 0)), None);
		assert_eq!(DisplayCaps::parse(&message(HDR, 50_000, 60_000, 0)), None);
		assert_eq!(DisplayCaps::parse(&message(HDR, 50_000, 0, 10_000)), None);
		let body = message(HDR, 50_000, 0, 0);
		assert_eq!(DisplayCaps::parse(&body[..LENGTH - 1]), None);
		let mut other = body.clone();
		other[0] = 2;
		assert_eq!(DisplayCaps::parse(&other), None);
	}

	#[test]
	fn later_bytes_are_ignored() {
		let mut body = message(HDR, 50_000, 0, 0);
		body.extend_from_slice(&[7; 8]);
		assert!(DisplayCaps::parse(&body).is_some());
	}
}
