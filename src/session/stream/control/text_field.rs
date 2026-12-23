//! Text field notices (control message 0x553B, both directions): the host tells a client that
//! asked when a text field of an app takes the keyboard focus and when no field has it any more,
//! so the client can show its own keyboard, with the layout the field wants.
//!
//! The fields come from ferriscope ([`ferriscope::TextFieldChange`]): native Wayland apps that
//! use `zwp_text_input_v3`; for GTK and Qt apps on X11 they come from the accessibility bus
//! ([`crate::session::accessibility`]). The client types into the field with the normal
//! UTF-8 text input.
//!
//! The request, little-endian: version u8 (not 0), flags u8 (bit 0: send notices; bit 1:
//! surrounding text; bit 2: element ids), the most text a notice may carry u16 (at most 4096
//! bytes). The host sends no surrounding text and no element ids (`TextInputVersion` 1), so it
//! reads bit 0 only.
//!
//! A notice, little-endian: version u8 (1), kind u8 (0 lower, 1 raise, 2 update), input type u8,
//! flags u8 (bit 0 sensitive, bit 1 no autocorrect, bit 2 no automatic capitals, bit 3 Enter
//! submits), serial u32 (one more for each notice), selection start u16 and end u16 (0xFFFF:
//! unknown), text length u16 (always 0 here), reserved u16.
//!
//! The input type, from the field's Wayland purpose and hints:
//!
//! | Purpose and hints | Input type | Flags |
//! |---|---|---|
//! | password, PIN | 6 password | sensitive |
//! | digits | 1 number | |
//! | number (sign and decimal point) | 2 decimal | |
//! | phone | 3 phone | |
//! | email | 4 email | |
//! | URL | 5 URL | |
//! | the `multiline` hint | 8 multiline | Enter does not submit |
//! | anything else | 0 text | |
//!
//! The `hidden_text` and `sensitive_data` hints set the sensitive flag for any purpose. A
//! sensitive field and the purposes that are not prose (digits, number, phone, email, URL,
//! terminal) set "no autocorrect" and "no automatic capitals"; the `lowercase` hint sets "no
//! automatic capitals" too. Prose keeps both, whatever its `completion`, `spellcheck` and
//! `auto_capitalization` hints say: most apps (a plain GTK entry, for one) send none of them, and
//! a phone keyboard without correction in every field would be worse than one with it in a
//! field that did not ask. Enter submits in every field that takes one line.
//!
//! The serial goes on across requests and clients of the session, so a client that turns the
//! notices off and on never sees a serial go back. A change that repeats the last notice is not
//! sent again.

use std::path::PathBuf;

use ferriscope::{TextField, TextFieldChange, TextPurpose};
use tokio::sync::broadcast;

use super::owner::next;
use crate::session::accessibility::FocusWatch;

/// Control message type of the request and the notices.
pub const TEXT_FIELD_MESSAGE: u16 = 0x553B;

/// The notice version: no element id after the text.
const VERSION: u8 = 1;

/// A selection the host does not know.
const SELECTION_UNKNOWN: u16 = 0xFFFF;

/// Bits of the notice flags.
mod flags {
	pub const SENSITIVE: u8 = 0x01;
	pub const NO_AUTOCORRECT: u8 = 0x02;
	pub const NO_AUTOCAPITALIZE: u8 = 0x04;
	pub const ENTER_SUBMITS: u8 = 0x08;
}

/// Parses a request: whether the client wants notices, or `None` for an invalid request.
pub fn parse_request(body: &[u8]) -> Option<bool> {
	let [version, flags, max_low, max_high, ..] = *body else {
		return None;
	};
	if version == 0 || u16::from_le_bytes([max_low, max_high]) > 4096 {
		return None;
	}
	Some(flags & 0x01 != 0)
}

/// The notices of the session, numbered from 1, while a client asks for them.
#[derive(Debug, Default)]
pub struct TextFieldNotices {
	serial: u32,
	/// A client asks for notices.
	on: bool,
	/// The change of the last notice since the client asked.
	last: Option<TextFieldChange>,
}

impl TextFieldNotices {
	pub fn new() -> Self {
		Self::default()
	}

	/// Whether a client asks for notices.
	pub fn on(&self) -> bool {
		self.on
	}

	/// Start (`true`) or stop the notices. Each start begins without a last notice.
	pub fn set(&mut self, on: bool) {
		self.on = on;
		self.last = None;
	}

	/// The notice of `change`, while notices are on and unless it repeats the last one.
	pub fn notice(&mut self, change: &TextFieldChange) -> Option<[u8; 16]> {
		if !self.on || self.last.as_ref() == Some(change) {
			return None;
		}
		self.last = Some(*change);
		self.serial = self.serial.wrapping_add(1);
		let (kind, input_type, flags) = match change {
			TextFieldChange::Lowered => (0, 0, 0),
			TextFieldChange::Raised(field) => {
				let (input_type, flags) = describe(field);
				(1, input_type, flags)
			},
		};
		let mut notice = [0u8; 16];
		notice[..4].copy_from_slice(&[VERSION, kind, input_type, flags]);
		notice[4..8].copy_from_slice(&self.serial.to_le_bytes());
		notice[8..10].copy_from_slice(&SELECTION_UNKNOWN.to_le_bytes());
		notice[10..12].copy_from_slice(&SELECTION_UNKNOWN.to_le_bytes());
		// The text length and the reserved bytes stay 0.
		Some(notice)
	}
}

/// The input type and flags of a field (see the module's table).
fn describe(field: &TextField) -> (u8, u8) {
	let hidden = matches!(field.purpose, TextPurpose::Password | TextPurpose::Pin);
	let input_type = match field.purpose {
		TextPurpose::Password | TextPurpose::Pin => 6,
		TextPurpose::Digits => 1,
		TextPurpose::Number => 2,
		TextPurpose::Phone => 3,
		TextPurpose::Email => 4,
		TextPurpose::Url => 5,
		_ if field.multiline => 8,
		_ => 0,
	};
	let sensitive = field.sensitive || hidden;
	let not_prose = matches!(
		field.purpose,
		TextPurpose::Digits
			| TextPurpose::Number
			| TextPurpose::Phone
			| TextPurpose::Email
			| TextPurpose::Url
			| TextPurpose::Terminal
	);
	let mut bits = 0;
	if sensitive {
		bits |= flags::SENSITIVE;
	}
	if sensitive || not_prose {
		bits |= flags::NO_AUTOCORRECT;
	}
	if sensitive || not_prose || field.lowercase {
		bits |= flags::NO_AUTOCAPITALIZE;
	}
	if !field.multiline {
		bits |= flags::ENTER_SUBMITS;
	}
	(input_type, bits)
}

/// The apps' focused text field: what the compositor knows of it, and for X11 apps what the
/// session's accessibility bus says, while the client wants to know.
pub(crate) struct FocusedField {
	changes: broadcast::Receiver<TextFieldChange>,
	wayland: TextFieldChange,
	x11: Option<FocusWatch>,
	/// The file system of the app's sandbox, where the accessibility bus is.
	sandbox_root: Option<PathBuf>,
}

impl FocusedField {
	pub fn new(changes: broadcast::Receiver<TextFieldChange>, sandbox_root: Option<PathBuf>) -> Self {
		Self {
			changes,
			wayland: TextFieldChange::Lowered,
			x11: None,
			sandbox_root,
		}
	}

	/// The field now, when it changed since the last call. Only the newest state counts, so a move
	/// from one field to the next keeps the client's keyboard up, and changes lost to a lag cannot
	/// leave it in a stale state.
	pub fn poll(&mut self, wanted: bool) -> Option<TextFieldChange> {
		let mut change = None;
		while let Some(newer) = next(&mut self.changes, || {}) {
			change = Some(newer);
		}
		if !wanted {
			self.x11 = None;
		} else if self.x11.is_none() {
			self.x11 = self.sandbox_root.clone().map(FocusWatch::new);
			self.wayland = TextFieldChange::Lowered;
		}
		let x11_changed = (self.x11.as_ref()).is_some_and(|watch| watch.changes.has_changed().unwrap_or(false));
		if change.is_none() && !x11_changed {
			return None;
		}
		self.wayland = change.unwrap_or(self.wayland);
		let x11 = (self.x11.as_mut()).map(|watch| *watch.changes.borrow_and_update());
		// The compositor knows more about a field than the accessibility bus, but some apps (GTK 3)
		// do not tell it that a field is for a password.
		Some(match (self.wayland, x11) {
			(TextFieldChange::Lowered, Some(x11)) => x11,
			(_, Some(TextFieldChange::Raised(x11))) if x11.sensitive => TextFieldChange::Raised(x11),
			_ => self.wayland,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn field(purpose: TextPurpose) -> TextField {
		TextField {
			purpose,
			..TextField::default()
		}
	}

	#[test]
	fn requests_turn_notices_on_and_off() {
		assert_eq!(parse_request(&[1, 0x01, 0, 0]), Some(true));
		// Surrounding text and element ids are asked for, but only notices count.
		assert_eq!(parse_request(&[1, 0x07, 0x00, 0x10]), Some(true));
		assert_eq!(parse_request(&[1, 0x00, 0, 0]), Some(false));
		assert_eq!(parse_request(&[0, 0x01, 0, 0]), None, "version 0");
		assert_eq!(parse_request(&[1, 0x01, 0x01, 0x10]), None, "more than 4096 bytes");
		assert_eq!(parse_request(&[1, 0x01, 0]), None, "short");
	}

	#[test]
	fn a_raise_and_a_lower_have_the_layout() {
		let mut notices = TextFieldNotices::new();
		notices.set(true);
		let prose = field(TextPurpose::Normal);
		assert_eq!(
			notices.notice(&TextFieldChange::Raised(prose)),
			Some([1, 1, 0, 0x08, 1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0])
		);
		assert_eq!(
			notices.notice(&TextFieldChange::Lowered),
			Some([1, 0, 0, 0, 2, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0])
		);
	}

	#[test]
	fn notices_go_only_while_on_and_not_twice() {
		let mut notices = TextFieldNotices::new();
		let raise = TextFieldChange::Raised(field(TextPurpose::Normal));
		assert_eq!(notices.notice(&raise), None, "off");
		notices.set(true);
		assert_eq!(notices.notice(&raise).map(|n| n[4]), Some(1));
		assert_eq!(notices.notice(&raise), None, "a repeat");
		notices.set(false);
		assert_eq!(notices.notice(&TextFieldChange::Lowered), None, "off again");
		// The serial goes on after the client asks again, and the field goes again.
		notices.set(true);
		assert_eq!(notices.notice(&raise).map(|n| n[4]), Some(2));
	}

	#[test]
	fn purposes_map_to_input_types() {
		let cases = [
			(TextPurpose::Normal, 0),
			(TextPurpose::Name, 0),
			(TextPurpose::Terminal, 0),
			(TextPurpose::Digits, 1),
			(TextPurpose::Number, 2),
			(TextPurpose::Phone, 3),
			(TextPurpose::Email, 4),
			(TextPurpose::Url, 5),
			(TextPurpose::Password, 6),
			(TextPurpose::Pin, 6),
		];
		for (purpose, input_type) in cases {
			assert_eq!(describe(&field(purpose)).0, input_type, "{purpose:?}");
		}
	}

	#[test]
	fn hidden_fields_are_sensitive() {
		for purpose in [TextPurpose::Password, TextPurpose::Pin] {
			assert_ne!(describe(&field(purpose)).1 & flags::SENSITIVE, 0, "{purpose:?}");
		}
		let hinted = TextField {
			sensitive: true,
			..field(TextPurpose::Normal)
		};
		assert_ne!(describe(&hinted).1 & flags::SENSITIVE, 0);
		assert_eq!(describe(&field(TextPurpose::Normal)).1 & flags::SENSITIVE, 0);
	}
}
