//! The cursor for clients that draw it themselves (Nightjar's cursor shape extension,
//! version 3).
//!
//! A client asks with a request (0x5540). While it is on, the compositor leaves the cursor out
//! of the video, and the host sends the cursor's look (0x5541, reliable) and, if the client
//! asked, its position (0x5542, unreliable). Images go once per id; later the id is shown again
//! while the client still has it among the last 32.
//!
//! A client that asks for the cursor's state (version 3, for automatic mouse mode) gets 0x5542
//! version 2 instead: the position, whether the cursor is visible, and the rectangle an app
//! confines it to. A change of the visibility or the rectangle goes twice with one sequence
//! number, unreliable and reliable; a move goes unreliable. The cursor is never in the video
//! while the client draws it, so the `COMPOSITED` flag is never set.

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
pub const CURSOR_SHAPE_VERSION: u8 = 3;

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

/// Cursor state flags (0x5542 version 2).
const VISIBLE: u8 = 1;
const CLIPPED: u8 = 2;

/// A request (0x5540).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
	pub enabled: bool,
	pub max_edge: u16,
	/// The client wants positions.
	pub positions: bool,
	/// The client wants the cursor's state (version 3), with positions.
	pub state: bool,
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
			state: flags & 3 == 3,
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
	/// The last position: x, y, visible.
	position: Option<(i32, i32, bool)>,
	/// The rectangle the pointer is confined to.
	clip: Option<(i32, i32, i32, i32)>,
	/// The flags and rectangle of the last state message, which the client has.
	sent_state: Option<(u8, [u16; 4])>,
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
		self.sent_state = None;
		self.request = request.enabled.then_some(request);
		Some(request.enabled)
	}

	/// The messages for a change of the cursor, with the stream of `size`.
	pub fn update(&mut self, update: &CursorUpdate, size: (u32, u32)) -> Vec<Message> {
		let Some(request) = self.request else {
			return Vec::new();
		};
		let shape = |kind: u8, id: u32| Message {
			kind: CURSOR_SHAPE_MESSAGE,
			body: header(1, kind, id).to_vec(),
			reliable: true,
		};
		let message = match update {
			CursorUpdate::Hidden => shape(HIDE, 0),
			CursorUpdate::Default => shape(DEFAULT, 0),
			CursorUpdate::Image(image) => {
				let id = image_id(image);
				if let Some(at) = self.sent.iter().position(|&sent| sent == id) {
					self.sent.remove(at);
					self.sent.push_back(id);
					return vec![shape(SHOW, id)];
				}
				let Some(body) = encode_image(image, id, request.max_edge) else {
					return vec![shape(DEFAULT, 0)];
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
			CursorUpdate::Clip(clip) => {
				self.clip = *clip;
				return if request.state { self.state(size) } else { Vec::new() };
			},
			CursorUpdate::Position { x, y, visible } => {
				self.position = Some((*x, *y, *visible));
				if !request.positions {
					return Vec::new();
				}
				if request.state {
					return self.state(size);
				}
				self.sequence = self.sequence.wrapping_add(1);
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
		};
		vec![message]
	}

	/// The cursor's state (0x5542 version 2): twice with one sequence number when the flags or
	/// the rectangle changed, else once, unreliable.
	fn state(&mut self, size: (u32, u32)) -> Vec<Message> {
		let Some((x, y, visible)) = self.position else {
			return Vec::new();
		};
		let mut flags = if visible { VISIBLE } else { 0 };
		let mut clip = [0u16; 4];
		if let Some((left, top, right, bottom)) = self.clip {
			flags |= CLIPPED;
			clip = [
				norm(left, size.0),
				norm(top, size.1),
				norm(right, size.0),
				norm(bottom, size.1),
			];
		}
		self.sequence = self.sequence.wrapping_add(1);
		let mut body = Vec::with_capacity(20);
		body.extend([2, flags]);
		body.extend(norm(x, size.0).to_le_bytes());
		body.extend(norm(y, size.1).to_le_bytes());
		body.extend([0, 0]);
		body.extend(self.sequence.to_le_bytes());
		for value in clip {
			body.extend(value.to_le_bytes());
		}
		let changed = self.sent_state != Some((flags, clip));
		self.sent_state = Some((flags, clip));
		let message = |reliable| Message {
			kind: CURSOR_POSITION_MESSAGE,
			body: body.clone(),
			reliable,
		};
		if changed {
			vec![message(false), message(true)]
		} else {
			vec![message(false)]
		}
	}
}

/// `at` normalized to `0..=65535` across `side` pixels.
fn norm(at: i32, side: u32) -> u16 {
	let at = at.clamp(0, side.saturating_sub(1) as i32) as u64;
	(at * 65535 / u64::from(side.saturating_sub(1).max(1))) as u16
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
				positions: false,
				state: false,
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
		assert!(shapes.update(&CursorUpdate::Hidden, (1920, 1080)).is_empty());
	}

	#[test]
	fn an_image_goes_once_and_is_shown_again_by_id() {
		let mut shapes = enabled(96, false);
		let first = shapes
			.update(&CursorUpdate::Image(image(24, 200)), (1920, 1080))
			.remove(0);
		assert_eq!((first.body[0], first.body[1]), (1, IMAGE));
		assert_eq!(first.body.len(), 20 + 24 * 24 * 4);
		assert_eq!(u16::from_le_bytes([first.body[12], first.body[13]]), 12);
		let id = &first.body[4..8];
		shapes.update(&CursorUpdate::Hidden, (1920, 1080)).remove(0);
		let again = shapes
			.update(&CursorUpdate::Image(image(24, 200)), (1920, 1080))
			.remove(0);
		assert_eq!(again.body.len(), 8);
		assert_eq!((again.body[1], &again.body[4..8]), (SHOW, id));
	}

	#[test]
	fn an_image_that_left_the_cache_goes_again() {
		let mut shapes = enabled(96, false);
		for value in 0..=CACHED_IDS as u8 {
			shapes
				.update(&CursorUpdate::Image(image(4, value)), (1920, 1080))
				.remove(0);
		}
		let first = shapes.update(&CursorUpdate::Image(image(4, 0)), (1920, 1080)).remove(0);
		assert_eq!(first.body[1], IMAGE);
	}

	#[test]
	fn a_new_request_starts_a_new_cache() {
		let mut shapes = enabled(96, false);
		shapes.update(&CursorUpdate::Image(image(4, 1)), (1920, 1080)).remove(0);
		assert_eq!(shapes.requested(&[1, 1, 96, 0]), Some(true));
		let again = shapes.update(&CursorUpdate::Image(image(4, 1)), (1920, 1080)).remove(0);
		assert_eq!(again.body[1], IMAGE);
	}

	#[test]
	fn large_images_shrink() {
		let mut shapes = enabled(96, false);
		let message = shapes
			.update(&CursorUpdate::Image(image(192, 255)), (1920, 1080))
			.remove(0);
		assert_eq!(message.body[0], 1);
		assert_eq!(u16::from_le_bytes([message.body[8], message.body[9]]), 96);
		assert_eq!(u16::from_le_bytes([message.body[12], message.body[13]]), 48);
		assert_eq!(message.body.len(), 20 + 96 * 96 * 4);
		assert!(message.body[20..].iter().all(|&byte| byte == 255));

		let mut shapes = enabled(127, false);
		let message = shapes
			.update(&CursorUpdate::Image(image(192, 255)), (1920, 1080))
			.remove(0);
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
	fn the_state_goes_twice_when_it_changes() {
		let mut shapes = CursorShapes::new();
		assert_eq!(shapes.requested(&[2, 1, 96, 0, 3]), Some(true));
		let position = |x| CursorUpdate::Position { x, y: 0, visible: true };
		// Nothing before the first position; then a first state, both ways.
		assert!(shapes.update(&CursorUpdate::Clip(None), (1920, 1080)).is_empty());
		let first = shapes.update(&position(0), (1920, 1080));
		assert_eq!(first.len(), 2);
		assert_eq!((first[0].reliable, first[1].reliable), (false, true));
		assert_eq!(first[0].body, first[1].body);
		assert_eq!(first[0].body.len(), 20);
		assert_eq!((first[0].body[0], first[0].body[1]), (2, VISIBLE));
		// A move goes once.
		let moved = shapes.update(&position(10), (1920, 1080));
		assert_eq!(moved.len(), 1);
		assert!(!moved[0].reliable);
		assert_eq!(moved[0].body[8], 2);
		// A clip goes twice, with its rectangle.
		let clipped = shapes.update(&CursorUpdate::Clip(Some((0, 0, 1919, 539))), (1920, 1080));
		assert_eq!(clipped.len(), 2);
		assert_eq!(clipped[0].body[1], VISIBLE | CLIPPED);
		assert_eq!(&clipped[0].body[12..20], &[0, 0, 0, 0, 0xff, 0xff, 0xe1, 0x7f]);
		// A state client that asks again gets the state both ways again.
		assert_eq!(shapes.requested(&[2, 1, 96, 0, 3]), Some(true));
		assert_eq!(shapes.update(&position(10), (1920, 1080)).len(), 2);
	}

	#[test]
	fn positions_go_only_when_asked() {
		let position = CursorUpdate::Position {
			x: 1919,
			y: 0,
			visible: true,
		};
		assert!(enabled(96, false).update(&position, (1920, 1080)).is_empty());
		let mut shapes = enabled(96, true);
		let message = shapes.update(&position, (1920, 1080)).remove(0);
		assert!(!message.reliable);
		assert_eq!(message.body, [1, 1, 0xff, 0xff, 0, 0, 0, 0, 1, 0, 0, 0]);
		let next = shapes.update(&position, (1920, 1080)).remove(0);
		assert_eq!(next.body[8], 2);
	}
}
