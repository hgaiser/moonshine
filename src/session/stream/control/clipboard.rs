//! Clipboard sync (control message 0x5508): what the client copies goes on the session's
//! clipboard, and what the session's apps copy goes to the client.
//!
//! A frame is little-endian: version u8 (1), kind u8 (1 UTF-8 text, 2 PNG; others are not
//! handled), token u32, length u32, then `length` bytes, at most [`MAX_FRAME_BYTES`] in all. The
//! sender picks a new token for each frame and drops a frame that comes back with a token it
//! sent, so a copy does not go back and forth. A client that asked with `rlClipboardSync=1`
//! starts with an empty text frame (hello); a client that did not ask gets the apps' copies once
//! its first frame arrives.

use std::collections::VecDeque;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use ferriscope::ClipboardData;

/// Control message type of clipboard sync.
pub const CLIPBOARD_MESSAGE: u16 = 0x5508;

/// The frame version.
const VERSION: u8 = 1;

/// The size of a frame before its data.
const HEADER_BYTES: usize = 10;

/// The largest frame: it must fit one encrypted control message.
const MAX_FRAME_BYTES: usize = 65_500;

const KIND_TEXT: u8 = 1;
const KIND_PNG: u8 = 2;

/// The MIME types that the compositor uses for the two kinds.
const TEXT: &str = "text/plain;charset=utf-8";
const PNG: &str = "image/png";

/// How many of its own tokens the host remembers.
const RECENT_TOKENS: usize = 32;

/// A frame: its kind, token and data.
#[derive(Debug, PartialEq, Eq)]
struct Frame<'a> {
	kind: u8,
	token: u32,
	data: &'a [u8],
}

impl<'a> Frame<'a> {
	fn parse(body: &'a [u8]) -> Option<Self> {
		if body.len() < HEADER_BYTES || body.len() > MAX_FRAME_BYTES || body[0] != VERSION {
			return None;
		}
		let length = u32::from_le_bytes(body[6..10].try_into().ok()?) as usize;
		let data = body.get(HEADER_BYTES..HEADER_BYTES.checked_add(length)?)?;
		Some(Self {
			kind: body[1],
			token: u32::from_le_bytes(body[2..6].try_into().ok()?),
			data,
		})
	}

	fn encode(&self) -> Vec<u8> {
		let mut out = Vec::with_capacity(HEADER_BYTES + self.data.len());
		out.push(VERSION);
		out.push(self.kind);
		out.extend(self.token.to_le_bytes());
		out.extend((self.data.len() as u32).to_le_bytes());
		out.extend_from_slice(self.data);
		out
	}
}

/// One client's side of clipboard sync.
pub(crate) struct ClipboardSync {
	/// Whether the client takes the apps' copies: after its hello or its first frame.
	active: bool,
	/// The tokens of the frames the host sent last.
	sent: VecDeque<u32>,
	random: SystemRandom,
}

impl ClipboardSync {
	pub fn new() -> Self {
		Self {
			active: false,
			sent: VecDeque::new(),
			random: SystemRandom::new(),
		}
	}

	/// A frame from the client: the data to put on the clipboard, if any. `may_set` says
	/// whether the device may set the clipboard.
	pub fn received(&mut self, body: &[u8], may_set: bool) -> Option<ClipboardData> {
		let Some(frame) = Frame::parse(body) else {
			tracing::debug!("Ignoring a malformed clipboard frame of {} bytes.", body.len());
			return None;
		};
		self.active = true;
		if self.sent.contains(&frame.token) {
			return None;
		}
		let mime_type = match frame.kind {
			// The hello.
			KIND_TEXT if frame.data.is_empty() => return None,
			KIND_TEXT if std::str::from_utf8(frame.data).is_ok() => TEXT,
			KIND_PNG if frame.data.starts_with(b"\x89PNG") => PNG,
			kind => {
				tracing::debug!("Ignoring a clipboard frame of kind {kind}.");
				return None;
			},
		};
		if !may_set {
			tracing::debug!("Dropping clipboard data the device may not set.");
			return None;
		}
		tracing::debug!("Client copied {} bytes of {mime_type}.", frame.data.len());
		Some(ClipboardData {
			mime_type: mime_type.to_string(),
			data: frame.data.to_vec(),
		})
	}

	/// The frame for an app's copy, if the client takes it. `may_read` says whether the device may
	/// read the clipboard.
	pub fn copied(&mut self, copy: &ClipboardData, may_read: bool) -> Option<Vec<u8>> {
		if !self.active || !may_read {
			return None;
		}
		let kind = match copy.mime_type.as_str() {
			TEXT => KIND_TEXT,
			PNG => KIND_PNG,
			_ => return None,
		};
		if HEADER_BYTES + copy.data.len() > MAX_FRAME_BYTES {
			tracing::debug!(
				"Not sending a copy of {} bytes: it does not fit a frame.",
				copy.data.len()
			);
			return None;
		}
		let mut token = [0u8; 4];
		self.random.fill(&mut token).ok()?;
		let token = u32::from_le_bytes(token);
		if self.sent.len() == RECENT_TOKENS {
			self.sent.pop_front();
		}
		self.sent.push_back(token);
		Some(
			Frame {
				kind,
				token,
				data: &copy.data,
			}
			.encode(),
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn frame(kind: u8, token: u32, data: &[u8]) -> Vec<u8> {
		Frame { kind, token, data }.encode()
	}

	fn text(text: &str) -> ClipboardData {
		ClipboardData {
			mime_type: TEXT.to_string(),
			data: text.as_bytes().to_vec(),
		}
	}

	#[test]
	fn copies_go_out_only_after_the_hello() {
		let mut sync = ClipboardSync::new();
		assert_eq!(sync.copied(&text("a"), true), None);
		assert_eq!(sync.received(&frame(KIND_TEXT, 7, b""), true), None);
		let out = sync.copied(&text("abc"), true).unwrap();
		let parsed = Frame::parse(&out).unwrap();
		assert_eq!((parsed.kind, parsed.data), (KIND_TEXT, &b"abc"[..]));
		// Without the read permission nothing goes out.
		assert_eq!(sync.copied(&text("abc"), false), None);
	}

	#[test]
	fn client_copies_reach_the_clipboard_once() {
		let mut sync = ClipboardSync::new();
		assert_eq!(sync.received(&frame(KIND_TEXT, 1, b"hi"), true), Some(text("hi")));
		assert_eq!(sync.received(&frame(KIND_TEXT, 1, b"hi"), false), None);
		// A frame that comes back with the host's own token is dropped.
		let out = sync.copied(&text("echo"), true).unwrap();
		assert_eq!(sync.received(&out, true), None);
		// A PNG, and kinds the host does not handle.
		let png = b"\x89PNG\r\n\x1a\nrest";
		assert_eq!(
			sync.received(&frame(KIND_PNG, 2, png), true).map(|d| d.mime_type),
			Some(PNG.to_string())
		);
		assert_eq!(sync.received(&frame(3, 3, b"{}"), true), None);
	}

	#[test]
	fn malformed_frames_are_ignored() {
		let mut sync = ClipboardSync::new();
		let mut short = frame(KIND_TEXT, 1, b"hello");
		short.truncate(12);
		assert_eq!(sync.received(&short, true), None);
		let mut version = frame(KIND_TEXT, 1, b"hello");
		version[0] = 2;
		assert_eq!(sync.received(&version, true), None);
		let big = ClipboardData {
			mime_type: TEXT.to_string(),
			data: vec![b'a'; MAX_FRAME_BYTES],
		};
		assert_eq!(sync.copied(&big, true), None);
	}
}
