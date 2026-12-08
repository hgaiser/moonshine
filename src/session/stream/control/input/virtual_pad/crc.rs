//! The CRC-32 that PlayStation pads append to their Bluetooth reports.
//!
//! It is the common CRC-32 (reflected, polynomial 0xEDB88320) over a seed byte and the report:
//! 0xA1 for input reports, 0xA2 for output reports and 0xA3 for feature reports.

pub(super) const INPUT_SEED: u8 = 0xA1;
pub(super) const OUTPUT_SEED: u8 = 0xA2;
pub(super) const FEATURE_SEED: u8 = 0xA3;

fn update(mut crc: u32, data: &[u8]) -> u32 {
	for &byte in data {
		crc ^= u32::from(byte);
		for _ in 0..8 {
			crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
		}
	}
	crc
}

/// The CRC of `seed` followed by `data`.
pub(super) fn crc32(seed: u8, data: &[u8]) -> u32 {
	!update(update(!0, &[seed]), data)
}

/// Write the CRC of everything before the last four bytes into the last four bytes.
pub(super) fn sign(seed: u8, report: &mut [u8]) {
	let end = report.len() - 4;
	let crc = crc32(seed, &report[..end]);
	report[end..].copy_from_slice(&crc.to_le_bytes());
}

/// Whether the last four bytes hold the CRC of the bytes before them.
pub(super) fn check(seed: u8, report: &[u8]) -> bool {
	let Some(end) = report.len().checked_sub(4) else {
		return false;
	};
	report[end..] == crc32(seed, &report[..end]).to_le_bytes()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn matches_the_standard_crc32() {
		// The check value of CRC-32 ("123456789"), with the seed byte in front.
		assert_eq!(!update(!0, b"123456789"), 0xCBF4_3926);
		assert_eq!(crc32(b'1', b"23456789"), 0xCBF4_3926);
	}

	#[test]
	fn sign_and_check() {
		let mut report = [0x31, 0x02, 0xAA, 0, 0, 0, 0];
		sign(OUTPUT_SEED, &mut report);
		assert!(check(OUTPUT_SEED, &report));
		assert!(!check(INPUT_SEED, &report));
		report[2] = 0xAB;
		assert!(!check(OUTPUT_SEED, &report));
	}
}
