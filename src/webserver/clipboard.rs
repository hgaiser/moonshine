//! `/actions/clipboard`: the session's clipboard over HTTPS, as Apollo and Rubylight serve it.
//!
//! `GET` gives what the clipboard holds (`type=png` for an image, otherwise text) or 404 when it
//! holds nothing of that kind; `POST` puts the body there and answers 200 with an empty body.
//! Reading needs the device's clipboard read permission, writing its clipboard set permission.
//! An image must be a PNG of at most [`MAX_IMAGE_BYTES`], [`MAX_SIDE`] pixels a side and
//! [`MAX_PIXELS`] pixels.

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
};

/// The largest image a client may put on the clipboard.
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// The largest text a client may put on the clipboard.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// The widest and tallest image.
pub const MAX_SIDE: u32 = 16384;
/// The most pixels of an image.
pub const MAX_PIXELS: u64 = 1 << 25;

const PNG: &str = "image/png";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The kind of clipboard data a request is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	Text,
	Png,
}

impl Kind {
	/// From the query: `type=png` for an image, text otherwise.
	pub fn of(query: Option<&str>) -> Self {
		let png = query
			.into_iter()
			.flat_map(|query| url::form_urlencoded::parse(query.as_bytes()))
			.any(|(key, value)| key == "type" && value.eq_ignore_ascii_case("png"));
		if png { Self::Png } else { Self::Text }
	}

	fn accepts(self, mime_type: &str) -> bool {
		match self {
			Self::Png => mime_type == PNG,
			Self::Text => mime_type.starts_with("text/plain") || mime_type == "UTF8_STRING" || mime_type == "STRING",
		}
	}
}

/// The width and height of a PNG, when it is one within the limits.
pub fn png_size(png: &[u8]) -> Option<(u32, u32)> {
	if png.len() < 24 || !png.starts_with(PNG_SIGNATURE) || &png[12..16] != b"IHDR" {
		return None;
	}
	let width = u32::from_be_bytes(png[16..20].try_into().ok()?);
	let height = u32::from_be_bytes(png[20..24].try_into().ok()?);
	let fits = (1..=MAX_SIDE).contains(&width)
		&& (1..=MAX_SIDE).contains(&height)
		&& u64::from(width) * u64::from(height) <= MAX_PIXELS;
	fits.then_some((width, height))
}

fn status(code: StatusCode, message: &'static str) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(message)));
	*response.status_mut() = code;
	response
}

fn refuse(code: StatusCode, message: &'static str) -> Box<Response<Full<Bytes>>> {
	Box::new(status(code, message))
}

/// What a request does: read the clipboard, or put data there.
pub enum ClipboardRequest {
	Read(Kind),
	Write(ferriscope::ClipboardData),
}

/// Reads a request: its kind, and for a POST its body, checked.
pub async fn read(request: Request<hyper::body::Incoming>) -> Result<ClipboardRequest, Box<Response<Full<Bytes>>>> {
	let kind = Kind::of(request.uri().query());
	match *request.method() {
		Method::GET => Ok(ClipboardRequest::Read(kind)),
		Method::POST => {
			let limit = match kind {
				Kind::Png => MAX_IMAGE_BYTES,
				Kind::Text => MAX_TEXT_BYTES,
			};
			let Ok(body) = Limited::new(request.into_body(), limit).collect().await else {
				return Err(refuse(
					StatusCode::PAYLOAD_TOO_LARGE,
					"The clipboard data is too large.",
				));
			};
			let body = body.to_bytes().to_vec();
			let data = match kind {
				Kind::Png => {
					if png_size(&body).is_none() {
						return Err(refuse(
							StatusCode::BAD_REQUEST,
							"The image is no PNG within the limits.",
						));
					}
					ferriscope::ClipboardData {
						mime_type: PNG.to_string(),
						data: body,
					}
				},
				Kind::Text => {
					if std::str::from_utf8(&body).is_err() {
						return Err(refuse(StatusCode::BAD_REQUEST, "The text is not UTF-8."));
					}
					ferriscope::ClipboardData {
						mime_type: "text/plain;charset=utf-8".to_string(),
						data: body,
					}
				},
			};
			Ok(ClipboardRequest::Write(data))
		},
		_ => Err(refuse(
			StatusCode::METHOD_NOT_ALLOWED,
			"The clipboard takes GET and POST.",
		)),
	}
}

/// The answer to a read: the clipboard's data of that kind, or 404.
pub fn answer(kind: Kind, held: Option<ferriscope::ClipboardData>) -> Response<Full<Bytes>> {
	match held.filter(|data| kind.accepts(&data.mime_type)) {
		Some(data) => {
			let mut response = Response::new(Full::new(Bytes::from(data.data)));
			let content_type = match kind {
				Kind::Png => HeaderValue::from_static(PNG),
				Kind::Text => HeaderValue::from_static("text/plain; charset=utf-8"),
			};
			response.headers_mut().insert(header::CONTENT_TYPE, content_type);
			response
		},
		None => status(StatusCode::NOT_FOUND, "The clipboard holds nothing of that kind."),
	}
}

/// The answer to a write.
pub fn written() -> Response<Full<Bytes>> {
	Response::new(Full::new(Bytes::new()))
}

/// The answer when no game runs.
pub fn no_session() -> Response<Full<Bytes>> {
	status(StatusCode::NOT_FOUND, "No game runs on this PC.")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn png(width: u32, height: u32) -> Vec<u8> {
		let mut png = PNG_SIGNATURE.to_vec();
		png.extend(13u32.to_be_bytes());
		png.extend(b"IHDR");
		png.extend(width.to_be_bytes());
		png.extend(height.to_be_bytes());
		png.extend([8, 6, 0, 0, 0]);
		png
	}

	#[test]
	fn the_query_picks_the_kind() {
		assert_eq!(Kind::of(Some("type=png")), Kind::Png);
		assert_eq!(Kind::of(Some("uniqueid=1&type=PNG")), Kind::Png);
		assert_eq!(Kind::of(Some("type=text")), Kind::Text);
		assert_eq!(Kind::of(None), Kind::Text);
	}

	#[test]
	fn only_pngs_within_the_limits_pass() {
		assert_eq!(png_size(&png(640, 480)), Some((640, 480)));
		assert_eq!(png_size(&png(0, 480)), None);
		assert_eq!(png_size(&png(16385, 1)), None);
		assert_eq!(png_size(&png(16384, 16384)), None);
		assert_eq!(png_size(&png(8192, 4096)), Some((8192, 4096)));
		assert_eq!(png_size(b"GIF89a................."), None);
	}

	#[test]
	fn a_read_gives_only_its_kind() {
		let image = ferriscope::ClipboardData {
			mime_type: PNG.to_string(),
			data: png(1, 1),
		};
		assert_eq!(answer(Kind::Png, Some(image.clone())).status(), StatusCode::OK);
		assert_eq!(answer(Kind::Text, Some(image)).status(), StatusCode::NOT_FOUND);
		let text = ferriscope::ClipboardData {
			mime_type: "text/plain;charset=utf-8".to_string(),
			data: b"hi".to_vec(),
		};
		assert_eq!(answer(Kind::Text, Some(text)).status(), StatusCode::OK);
		assert_eq!(answer(Kind::Png, None).status(), StatusCode::NOT_FOUND);
	}
}
