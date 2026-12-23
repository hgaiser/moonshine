//! Screen change (control message 0x555E): a foldable says which of its two screens it plays on
//! now, and the host answers which size its display has.
//!
//! The client named both sizes at launch (`rlScreenChange=1&rlOtherScreen=WxH`). It changes the
//! picture first, with a reconfigure (0x5532). The compositor's output takes that size with the
//! picture, so the display already has it when this message comes, and the host only confirms it.
//!
//! Every message has 12 bytes, little-endian: version u8 (1), kind u8 (1 select, 2 cancel, 3
//! result), screen u8 (0 the launch's, 1 the other, 255 none), reason u8, serial u32 (not 0),
//! width u16 and height u16.

/// Control message type of the requests and results.
pub const SCREEN_CHANGE_MESSAGE: u16 = 0x555E;
/// The version in `/serverinfo`'s `ScreenChangeVersion`.
pub const VERSION: u8 = 1;

const SELECT: u8 = 1;
const RESULT: u8 = 3;
const NO_SCREEN: u8 = 255;

/// How a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Reason {
	Applied = 0,
	/// The device does not own the display.
	Ineligible = 3,
	/// The display does not have the size the client shows.
	VideoMismatch = 6,
}

/// The answer to a request `body`, for a display of `size`; `None` for a guest, whose stream does
/// not set the display. A cancel gets no answer: every selection was answered when it came.
pub fn answer(body: &[u8], size: Option<(u32, u32)>) -> Option<[u8; 12]> {
	let body: &[u8; 12] = body.try_into().ok()?;
	let [VERSION, SELECT, screen @ (0 | 1), 0, serial @ .., _, _, _, _] = body else {
		return None;
	};
	let word = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
	let shown = (word(8), word(10));
	if *serial == [0; 4] || shown.0 == 0 || shown.1 == 0 {
		return None;
	}
	let reason = match size {
		None => Reason::Ineligible,
		Some(size) if size == (shown.0.into(), shown.1.into()) => Reason::Applied,
		Some(_) => Reason::VideoMismatch,
	};
	let (screen, display) = match reason {
		Reason::Applied => (*screen, shown),
		_ => (NO_SCREEN, (0, 0)),
	};
	let mut answer = [0; 12];
	answer[..4].copy_from_slice(&[VERSION, RESULT, screen, reason as u8]);
	answer[4..8].copy_from_slice(serial);
	answer[8..10].copy_from_slice(&display.0.to_le_bytes());
	answer[10..].copy_from_slice(&display.1.to_le_bytes());
	Some(answer)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The other screen, 2000x1800 (0x07d0 x 0x0708), with serial 5.
	const SELECT_OTHER: [u8; 12] = [1, 1, 1, 0, 5, 0, 0, 0, 0xd0, 0x07, 0x08, 0x07];

	#[test]
	fn a_display_with_the_pictures_size_is_confirmed() {
		assert_eq!(
			answer(&SELECT_OTHER, Some((2000, 1800))),
			Some([1, 3, 1, 0, 5, 0, 0, 0, 0xd0, 0x07, 0x08, 0x07])
		);
		assert_eq!(
			answer(&SELECT_OTHER, Some((1920, 1080))),
			Some([1, 3, 255, 6, 5, 0, 0, 0, 0, 0, 0, 0])
		);
		assert_eq!(
			answer(&SELECT_OTHER, None),
			Some([1, 3, 255, 3, 5, 0, 0, 0, 0, 0, 0, 0])
		);
	}

	#[test]
	fn other_messages_get_no_answer() {
		let changed = |at: usize, value: u8| {
			let mut body = SELECT_OTHER;
			body[at] = value;
			answer(&body, Some((2000, 1800)))
		};
		for (at, value) in [(0, 2), (1, 2), (1, 3), (2, 2), (3, 1), (4, 0)] {
			assert_eq!(changed(at, value), None, "byte {at} = {value}");
		}
		assert_eq!(answer(&SELECT_OTHER[..11], Some((2000, 1800))), None);
	}
}
