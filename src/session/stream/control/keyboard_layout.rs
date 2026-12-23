//! The client's keyboard layout (control message 0x553E, client to host): the session's keymap
//! follows it, so a key types what its label on the client's keyboard shows.
//!
//! Clients send key positions (Windows virtual keys of a US keyboard), and the keymap turns them
//! into characters. A client sends its layout after the stream starts and again when it changes.
//!
//! The message, little-endian: version u8 (not 0), source u8, tag length u8 (at most 64),
//! reserved u8, Windows layout id u32 (0 when unknown), then the tag in printable ASCII. Bytes
//! after the tag are for later versions.

/// Control message type of the client's keyboard layout.
pub const KEYBOARD_LAYOUT_MESSAGE: u16 = 0x553E;

/// The longest tag.
const MAX_TAG: usize = 64;

/// A layout as XKB names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XkbLayout {
	pub layout: String,
	pub variant: String,
}

impl XkbLayout {
	fn new(layout: &str, variant: &str) -> Self {
		Self {
			layout: layout.to_string(),
			variant: variant.to_string(),
		}
	}
}

/// The XKB layout of a layout message, or `None` for a malformed message or a layout this host
/// does not know.
pub fn parse(body: &[u8]) -> Option<XkbLayout> {
	let [version, source, tag_length, _, a, b, c, d, rest @ ..] = body else {
		return None;
	};
	if *version == 0 || usize::from(*tag_length) > MAX_TAG {
		return None;
	}
	let tag = rest.get(..usize::from(*tag_length))?;
	if !tag.iter().all(u8::is_ascii_graphic) {
		return None;
	}
	let tag = std::str::from_utf8(tag).ok()?;
	let windows_id = u32::from_le_bytes([*a, *b, *c, *d]);
	match source {
		// The source is unknown: the Windows id can still name it.
		0 => from_windows_id(windows_id),
		1 => from_windows_id(windows_id),
		2 => from_language(tag),
		3 => from_xkb(tag),
		_ => None,
	}
}

/// An XKB name such as `de` or `de(nodeadkeys)`.
fn from_xkb(tag: &str) -> Option<XkbLayout> {
	let (layout, variant) = match tag.split_once('(') {
		Some((layout, variant)) => (layout, variant.strip_suffix(')')?),
		None => (tag, ""),
	};
	let name = |text: &str| {
		text.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
	};
	(!layout.is_empty() && name(layout) && name(variant)).then(|| XkbLayout::new(layout, variant))
}

/// A BCP-47 tag such as `de-DE`: the region picks the layout where it differs by region, else
/// the language does.
fn from_language(tag: &str) -> Option<XkbLayout> {
	let mut parts = tag.split(['-', '_']);
	let language = parts.next()?.to_ascii_lowercase();
	// The region is the first part of two letters; a script (`Latn`) comes before it.
	let region = parts.find(|part| part.len() == 2).map(str::to_ascii_uppercase);
	let by_region = match (language.as_str(), region.as_deref()) {
		("en", Some("GB" | "IE")) => Some(("gb", "")),
		("pt", Some("BR")) => Some(("br", "")),
		("fr", Some("CA")) => Some(("ca", "")),
		("fr", Some("CH")) => Some(("ch", "fr")),
		("fr" | "nl", Some("BE")) => Some(("be", "")),
		("de", Some("CH")) => Some(("ch", "")),
		("de", Some("AT")) => Some(("at", "")),
		("es", Some(region)) if region != "ES" => Some(("latam", "")),
		_ => None,
	};
	let (layout, variant) = by_region.or_else(|| {
		let layout = match language.as_str() {
			// Most of the Dutch and Chinese type on US keyboards.
			"en" | "nl" | "zh" => "us",
			"de" => "de",
			"fr" => "fr",
			"es" => "es",
			"it" => "it",
			"pt" => "pt",
			"ja" => "jp",
			"ko" => "kr",
			"ru" => "ru",
			"uk" => "ua",
			"pl" => "pl",
			"cs" => "cz",
			"sk" => "sk",
			"hu" => "hu",
			"ro" => "ro",
			"bg" => "bg",
			"hr" => "hr",
			"sl" => "si",
			"sr" => "rs",
			"el" => "gr",
			"tr" => "tr",
			"he" => "il",
			"ar" => "ara",
			"sv" => "se",
			"da" => "dk",
			"nb" | "nn" | "no" => "no",
			"fi" => "fi",
			"is" => "is",
			"et" => "ee",
			"lv" => "lv",
			"lt" => "lt",
			_ => return None,
		};
		Some((layout, ""))
	})?;
	Some(XkbLayout::new(layout, variant))
}

/// A Windows keyboard layout id (KLID) such as 0x00000407.
fn from_windows_id(id: u32) -> Option<XkbLayout> {
	let (layout, variant) = match id {
		0x0000_0409 => ("us", ""),
		0x0002_0409 => ("us", "intl"),
		0x0001_0409 => ("us", "dvorak"),
		0x0000_0809 => ("gb", ""),
		0x0000_1809 => ("ie", ""),
		0x0000_0407 => ("de", ""),
		0x0000_0C07 => ("at", ""),
		0x0000_0807 => ("ch", ""),
		0x0000_100C => ("ch", "fr"),
		0x0000_040C => ("fr", ""),
		0x0000_080C => ("be", ""),
		0x0000_0813 => ("be", ""),
		0x0000_0C0C => ("ca", "fr-legacy"),
		0x0000_1009 => ("ca", ""),
		0x0001_1009 => ("ca", "multix"),
		0x0000_0413 => ("nl", ""),
		0x0000_040A | 0x0000_0C0A => ("es", ""),
		0x0000_080A => ("latam", ""),
		0x0000_0410 => ("it", ""),
		0x0000_0816 => ("pt", ""),
		0x0000_0416 | 0x0001_0416 => ("br", ""),
		0x0000_0406 => ("dk", ""),
		0x0000_041D => ("se", ""),
		0x0000_0414 => ("no", ""),
		0x0000_040B => ("fi", ""),
		0x0000_040F => ("is", ""),
		0x0000_0415 => ("pl", ""),
		0x0000_0405 => ("cz", ""),
		0x0000_041B => ("sk", ""),
		0x0000_040E => ("hu", ""),
		0x0000_0418 | 0x0001_0418 => ("ro", ""),
		0x0000_041A => ("hr", ""),
		0x0000_0424 => ("si", ""),
		0x0000_0425 => ("ee", ""),
		0x0000_0426 => ("lv", ""),
		0x0000_0427 => ("lt", ""),
		0x0000_0408 => ("gr", ""),
		0x0000_041F => ("tr", ""),
		0x0000_0419 => ("ru", ""),
		0x0000_0422 => ("ua", ""),
		0x0000_0402 => ("bg", ""),
		0x0000_040D => ("il", ""),
		0x0000_0401 => ("ara", ""),
		0x0000_0411 => ("jp", ""),
		0x0000_0412 => ("kr", ""),
		_ => return None,
	};
	Some(XkbLayout::new(layout, variant))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn message(source: u8, windows_id: u32, tag: &str) -> Vec<u8> {
		let mut body = vec![1, source, tag.len() as u8, 0];
		body.extend_from_slice(&windows_id.to_le_bytes());
		body.extend_from_slice(tag.as_bytes());
		body
	}

	#[test]
	fn an_xkb_tag_names_layout_and_variant() {
		assert_eq!(
			parse(&message(3, 0, "de(nodeadkeys)")),
			Some(XkbLayout::new("de", "nodeadkeys"))
		);
		assert_eq!(parse(&message(3, 0, "fr")), Some(XkbLayout::new("fr", "")));
		assert_eq!(parse(&message(3, 0, "de(nodeadkeys")), None);
		assert_eq!(parse(&message(3, 0, "de;rm")), None);
	}

	#[test]
	fn a_language_tag_picks_the_layout_of_its_region() {
		assert_eq!(parse(&message(2, 0, "de-DE")), Some(XkbLayout::new("de", "")));
		assert_eq!(parse(&message(2, 0, "de-CH")), Some(XkbLayout::new("ch", "")));
		assert_eq!(parse(&message(2, 0, "en-GB")), Some(XkbLayout::new("gb", "")));
		assert_eq!(parse(&message(2, 0, "sr-Latn-RS")), Some(XkbLayout::new("rs", "")));
		assert_eq!(parse(&message(2, 0, "es-MX")), Some(XkbLayout::new("latam", "")));
		assert_eq!(parse(&message(2, 0, "xx-YY")), None);
	}

	#[test]
	fn a_windows_id_is_looked_up() {
		assert_eq!(parse(&message(1, 0x0000_0407, "")), Some(XkbLayout::new("de", "")));
		assert_eq!(parse(&message(0, 0x0002_0409, "")), Some(XkbLayout::new("us", "intl")));
		assert_eq!(parse(&message(1, 0x1234_5678, "")), None);
	}

	#[test]
	fn malformed_messages_are_refused() {
		let mut zero_version = message(3, 0, "de");
		zero_version[0] = 0;
		assert_eq!(parse(&zero_version), None);
		assert_eq!(parse(&message(3, 0, "de")[..9]), None);
		assert_eq!(parse(&message(9, 0, "de")), None);
		assert_eq!(parse(&message(3, 0, "d e")), None);
		// Bytes after the tag are for later versions.
		let mut longer = message(3, 0, "de");
		longer.extend_from_slice(&[7, 7]);
		assert_eq!(parse(&longer), Some(XkbLayout::new("de", "")));
	}
}
