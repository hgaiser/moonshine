//! The cursor for clients that draw it themselves (Nightjar's cursor shape extension,
//! version 2).
//!
//! A client asks with a request (0x5540). While it is on, the compositor leaves the cursor out
//! of the video, and the host sends the cursor's look (0x5541, reliable) and, if the client
//! asked, its position (0x5542, unreliable). Images go once per id; later the id is shown again
//! while the client still has it among the last 32.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use ferriscope::{CursorImageData, CursorUpdate};

/// A client's request to start or stop.
pub const CURSOR_REQUEST_MESSAGE: u16 = 0x5540;
/// The cursor's look, to the client.
pub const CURSOR_SHAPE_MESSAGE: u16 = 0x5541;
/// The cursor's position, to the client.
pub const CURSOR_POSITION_MESSAGE: u16 = 0x5542;
/// The version of the extension this host speaks.
pub const CURSOR_SHAPE_VERSION: u8 = 2;

/// The largest image edge a version 1 client takes; larger requests need version 2 images.
const VERSION_1_EDGE: u16 = 96;
/// The largest image edge of any request.
const MAX_EDGE: u16 = 127;
/// The ids the client keeps.
const CACHED_IDS: usize = 32;
/// The largest original extent a version 2 image may give.
const MAX_ORIGINAL_EDGE: u32 = 1024;

const HIDE: u8 = 0;
const DEFAULT: u8 = 1;
const SHOW: u8 = 2;
const IMAGE: u8 = 3;

/// A request (0x5540).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
	pub enabled: bool,
	pub max_edge: u16,
	/// The client wants positions.
	pub positions: bool,
}

impl Request {
	/// Parses version u8 (1 or 2), enabled u8, max edge u16 LE and, from version 2, flags u8.
	pub fn parse(body: &[u8]) -> Option<Self> {
		let (version, enabled, edge) = (*body.first()?, *body.get(1)?, body.get(2..4)?);
		let max_edge = u16::from_le_bytes([edge[0], edge[1]]);
		let flags = match version {
			1 => 0,
			2 => *body.get(4)?,
			_ => return None,
		};
		if enabled > 1 || (enabled == 1 && !(1..=MAX_EDGE).contains(&max_edge)) {
			return None;
		}
		Some(Self {
			enabled: enabled == 1,
			max_edge,
			positions: flags & 1 != 0,
		})
	}
}

/// A message to the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
	pub kind: u16,
	pub body: Vec<u8>,
	/// Lost positions need no resend: a newer one follows.
	pub reliable: bool,
}

/// The cursor session of one client.
#[derive(Debug, Default)]
pub struct CursorShapes {
	request: Option<Request>,
	/// The ids the client has, the most recently used last.
	sent: VecDeque<u32>,
	sequence: u32,
}

impl CursorShapes {
	pub fn new() -> Self {
		Self::default()
	}

	/// Whether the client draws the cursor.
	pub fn active(&self) -> bool {
		self.request.is_some()
	}

	/// A request: `Some(separate)` when the compositor must change, `None` for an invalid one.
	/// Every enable starts a new session.
	pub fn requested(&mut self, body: &[u8]) -> Option<bool> {
		let request = Request::parse(body)?;
		self.sent.clear();
		self.request = request.enabled.then_some(request);
		Some(request.enabled)
	}

	/// The messages for a change of the cursor, with the stream of `size`.
	pub fn update(&mut self, update: &CursorUpdate, size: (u32, u32)) -> Option<Message> {
		let request = self.request?;
		let shape = |kind: u8, id: u32| Message {
			kind: CURSOR_SHAPE_MESSAGE,
			body: header(1, kind, id).to_vec(),
			reliable: true,
		};
		Some(match update {
			CursorUpdate::Hidden => shape(HIDE, 0),
			CursorUpdate::Default => shape(DEFAULT, 0),
			CursorUpdate::Image(image) => {
				let id = image_id(image);
				if let Some(at) = self.sent.iter().position(|&sent| sent == id) {
					self.sent.remove(at);
					self.sent.push_back(id);
					return Some(shape(SHOW, id));
				}
				let Some(body) = encode_image(image, id, request.max_edge) else {
					return Some(shape(DEFAULT, 0));
				};
				if self.sent.len() == CACHED_IDS {
					self.sent.pop_front();
				}
				self.sent.push_back(id);
				Message {
					kind: CURSOR_SHAPE_MESSAGE,
					body,
					reliable: true,
				}
			},
			CursorUpdate::Position { x, y, visible } => {
				if !request.positions {
					return None;
				}
				self.sequence = self.sequence.wrapping_add(1);
				let norm = |at: i32, side: u32| {
					let at = at.clamp(0, side.saturating_sub(1) as i32) as u64;
					(at * 65535 / u64::from(side.saturating_sub(1).max(1))) as u16
				};
				let mut body = Vec::with_capacity(12);
				body.extend([1, u8::from(*visible)]);
				body.extend(norm(*x, size.0).to_le_bytes());
				body.extend(norm(*y, size.1).to_le_bytes());
				body.extend([0, 0]);
				body.extend(self.sequence.to_le_bytes());
				Message {
					kind: CURSOR_POSITION_MESSAGE,
					body,
					reliable: false,
				}
			},
		})
	}
}

/// version u8, kind u8, reserved u16, id u32 LE.
fn header(version: u8, kind: u8, id: u32) -> [u8; 8] {
	let mut header = [version, kind, 0, 0, 0, 0, 0, 0];
	header[4..].copy_from_slice(&id.to_le_bytes());
	header
}

/// An id for the image: the same image keeps its id, and 0 is never used.
fn image_id(image: &CursorImageData) -> u32 {
	let mut hasher = std::collections::hash_map::DefaultHasher::new();
	image.hash(&mut hasher);
	(hasher.finish() as u32).max(1)
}

/// An `IMAGE` message, shrunk to `max_edge` if it is larger: version 1, or version 2 with the
/// original extent when it was shrunk for a client that takes more than 96.
fn encode_image(image: &CursorImageData, id: u32, max_edge: u16) -> Option<Vec<u8>> {
	let (width, height) = (image.width, image.height);
	if width == 0 || height == 0 || image.rgba.len() != (width * height * 4) as usize {
		return None;
	}
	let edge = u32::from(max_edge);
	let shrunk = width > edge || height > edge;
	let (new_width, new_height) = if shrunk {
		let longest = width.max(height);
		((width * edge / longest).max(1), (height * edge / longest).max(1))
	} else {
		(width, height)
	};
	let original = shrunk && max_edge > VERSION_1_EDGE && width.max(height) <= MAX_ORIGINAL_EDGE;
	let pixels = if shrunk {
		shrink(&image.rgba, width, height, new_width, new_height)
	} else {
		image.rgba.clone()
	};
	let hotspot_x = (image.hotspot_x * new_width / width).min(new_width - 1);
	let hotspot_y = (image.hotspot_y * new_height / height).min(new_height - 1);

	let mut body = Vec::with_capacity(24 + pixels.len());
	body.extend(header(if original { 2 } else { 1 }, IMAGE, id));
	for value in [new_width, new_height, hotspot_x, hotspot_y] {
		body.extend((value as u16).to_le_bytes());
	}
	// RGBA8888, reserved, and a scale of 100%: ferriscope's output has no scale.
	body.extend([1, 0]);
	body.extend(100u16.to_le_bytes());
	if original {
		body.extend((width as u16).to_le_bytes());
		body.extend((height as u16).to_le_bytes());
	}
	body.extend(pixels);
	Some(body)
}

/// Shrinks straight RGBA by averaging each target pixel's source area, weighted by alpha.
fn shrink(rgba: &[u8], width: u32, height: u32, new_width: u32, new_height: u32) -> Vec<u8> {
	let mut out = Vec::with_capacity((new_width * new_height * 4) as usize);
	for row in 0..new_height {
		let (top, bottom) = (
			row * height / new_height,
			((row + 1) * height / new_height).max(row * height / new_height + 1),
		);
		for column in 0..new_width {
			let (left, right) = (
				column * width / new_width,
				((column + 1) * width / new_width).max(column * width / new_width + 1),
			);
			let (mut sum, mut alpha, mut count) = ([0u64; 3], 0u64, 0u64);
			for y in top..bottom {
				for x in left..right {
					let at = ((y * width + x) * 4) as usize;
					let a = u64::from(rgba[at + 3]);
					for (channel, total) in sum.iter_mut().enumerate() {
						*total += u64::from(rgba[at + channel]) * a;
					}
					alpha += a;
					count += 1;
				}
			}
			let colour = |total: u64| total.checked_div(alpha).unwrap_or(0) as u8;
			out.extend([
				colour(sum[0]),
				colour(sum[1]),
				colour(sum[2]),
				((alpha + count / 2) / count) as u8,
			]);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn image(side: u32, value: u8) -> CursorImageData {
		CursorImageData {
			width: side,
			height: side,
			hotspot_x: side / 2,
			hotspot_y: side / 2,
			rgba: vec![value; (side * side * 4) as usize],
		}
	}

	fn enabled(max_edge: u16, positions: bool) -> CursorShapes {
		let mut shapes = CursorShapes::new();
		let mut body = vec![2, 1];
		body.extend(max_edge.to_le_bytes());
		body.push(u8::from(positions));
		assert_eq!(shapes.requested(&body), Some(true));
		shapes
	}

	#[test]
	fn requests_parse() {
		assert_eq!(
			Request::parse(&[1, 1, 96, 0]),
			Some(Request {
				enabled: true,
				max_edge: 96,
				positions: false
			})
		);
		assert_eq!(
			Request::parse(&[2, 1, 127, 0, 1]).map(|request| request.positions),
			Some(true)
		);
		assert_eq!(Request::parse(&[2, 1, 128, 0, 1]), None);
		assert_eq!(Request::parse(&[2, 1, 96, 0]), None);
		assert_eq!(Request::parse(&[3, 1, 96, 0, 0]), None);
		assert_eq!(
			Request::parse(&[1, 0, 0, 0]).map(|request| request.enabled),
			Some(false)
		);
	}

	#[test]
	fn nothing_is_sent_before_a_request() {
		let mut shapes = CursorShapes::new();
		assert_eq!(shapes.update(&CursorUpdate::Hidden, (1920, 1080)), None);
	}

	#[test]
	fn an_image_goes_once_and_is_shown_again_by_id() {
		let mut shapes = enabled(96, false);
		let first = shapes
			.update(&CursorUpdate::Image(image(24, 200)), (1920, 1080))
			.unwrap();
		assert_eq!((first.body[0], first.body[1]), (1, IMAGE));
		assert_eq!(first.body.len(), 20 + 24 * 24 * 4);
		assert_eq!(u16::from_le_bytes([first.body[12], first.body[13]]), 12);
		let id = &first.body[4..8];
		shapes.update(&CursorUpdate::Hidden, (1920, 1080)).unwrap();
		let again = shapes
			.update(&CursorUpdate::Image(image(24, 200)), (1920, 1080))
			.unwrap();
		assert_eq!(again.body.len(), 8);
		assert_eq!((again.body[1], &again.body[4..8]), (SHOW, id));
	}

	#[test]
	fn an_image_that_left_the_cache_goes_again() {
		let mut shapes = enabled(96, false);
		for value in 0..=CACHED_IDS as u8 {
			shapes
				.update(&CursorUpdate::Image(image(4, value)), (1920, 1080))
				.unwrap();
		}
		let first = shapes.update(&CursorUpdate::Image(image(4, 0)), (1920, 1080)).unwrap();
		assert_eq!(first.body[1], IMAGE);
	}

	#[test]
	fn a_new_request_starts_a_new_cache() {
		let mut shapes = enabled(96, false);
		shapes.update(&CursorUpdate::Image(image(4, 1)), (1920, 1080)).unwrap();
		assert_eq!(shapes.requested(&[1, 1, 96, 0]), Some(true));
		let again = shapes.update(&CursorUpdate::Image(image(4, 1)), (1920, 1080)).unwrap();
		assert_eq!(again.body[1], IMAGE);
	}

	#[test]
	fn large_images_shrink() {
		let mut shapes = enabled(96, false);
		let message = shapes
			.update(&CursorUpdate::Image(image(192, 255)), (1920, 1080))
			.unwrap();
		assert_eq!(message.body[0], 1);
		assert_eq!(u16::from_le_bytes([message.body[8], message.body[9]]), 96);
		assert_eq!(u16::from_le_bytes([message.body[12], message.body[13]]), 48);
		assert_eq!(message.body.len(), 20 + 96 * 96 * 4);
		assert!(message.body[20..].iter().all(|&byte| byte == 255));

		let mut shapes = enabled(127, false);
		let message = shapes
			.update(&CursorUpdate::Image(image(192, 255)), (1920, 1080))
			.unwrap();
		assert_eq!(message.body[0], 2);
		assert_eq!(u16::from_le_bytes([message.body[8], message.body[9]]), 127);
		assert_eq!(u16::from_le_bytes([message.body[20], message.body[21]]), 192);
		assert_eq!(message.body.len(), 24 + 127 * 127 * 4);
	}

	#[test]
	fn transparent_pixels_do_not_darken_a_shrunk_image() {
		// A white pixel next to a transparent black one gives white at half alpha.
		let rgba = [255, 255, 255, 255, 0, 0, 0, 0];
		assert_eq!(shrink(&rgba, 2, 1, 1, 1), vec![255, 255, 255, 128]);
	}

	#[test]
	fn positions_go_only_when_asked() {
		let position = CursorUpdate::Position {
			x: 1919,
			y: 0,
			visible: true,
		};
		assert_eq!(enabled(96, false).update(&position, (1920, 1080)), None);
		let mut shapes = enabled(96, true);
		let message = shapes.update(&position, (1920, 1080)).unwrap();
		assert!(!message.reliable);
		assert_eq!(message.body, [1, 1, 0xff, 0xff, 0, 0, 0, 0, 1, 0, 0, 0]);
		let next = shapes.update(&position, (1920, 1080)).unwrap();
		assert_eq!(next.body[8], 2);
	}
}
